from datetime import UTC, datetime
from io import BytesIO
from uuid import uuid4

import openpyxl
from fastapi.testclient import TestClient

from cs_agent.main import app


def _workbook_bytes() -> bytes:
    workbook = openpyxl.Workbook()
    sheet = workbook.active
    sheet.append(["标题"])
    sheet.append(
        ["序号", "板块", "场景 / 项目", "客户说的话（触发情形）", "规则 / 回复话术内容", "备注（禁止 / 注意）"]
    )
    sheet.append([1, "售后规则", "轻度运输破损", "小划痕 掉漆", "先给修复膏，再给补偿XX元", "不提退货"])
    stream = BytesIO()
    workbook.save(stream)
    return stream.getvalue()


def test_health() -> None:
    client = TestClient(app)
    response = client.get("/health")
    assert response.status_code == 200
    assert response.json()["status"] == "ok"


def test_memory_collector_event_is_accepted() -> None:
    client = TestClient(app)
    response = client.post(
        "/v1/platform/events",
        json={
            "event_id": f"qn-local-{uuid4()}",
            "platform": "taobao",
            "shop_id": "shop-test",
            "conversation_id": "shop-test.1-buyer.1#11001",
            "event_type": "message",
            "occurred_at": datetime.now(UTC).isoformat(),
            "message_text": "qn-local-test",
            "payload": {"source": "qianniu_local_collector"},
        },
    )
    assert response.status_code == 200
    assert response.json()["accepted"] is True
    assert response.json()["duplicate"] is False


def test_import_event_and_decision_flow() -> None:
    client = TestClient(app)
    imported = client.post(
        "/v1/knowledge/import/xlsx",
        files={
            "file": (
                "sample.xlsx",
                _workbook_bytes(),
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            )
        },
    )
    assert imported.status_code == 200
    assert imported.json()["imported_count"] == 1
    imported_id = imported.json()["knowledge_ids"][0]
    approved = client.post(f"/v1/knowledge/{imported_id}/approve")
    assert approved.status_code == 200

    event = client.post(
        "/v1/platform/events",
        json={
            "event_id": "evt-test-1",
            "platform": "manual",
            "shop_id": "shop-test",
            "conversation_id": "conv-test",
            "event_type": "message",
            "occurred_at": datetime.now(UTC).isoformat(),
            "buyer_id": "buyer-test",
            "order_ids": ["order-test"],
            "message_text": "客户说床有小划痕，应该怎么处理？",
        },
    )
    assert event.status_code == 200
    assert event.json()["association_status"] == "confirmed"

    decision = client.post(
        "/v1/context/decision",
        json={
            "platform": "manual",
            "shop_id": "shop-test",
            "conversation_id": "conv-test",
            "message": "客户说床有小划痕，应该怎么处理？",
            "order_ids": ["order-test"],
        },
    )
    assert decision.status_code == 200
    body = decision.json()
    assert body["evidence_ids"]
    assert any(signal["code"] == "MANUAL_AMOUNT_REQUIRED" for signal in body["operator_signals"])


def test_knowledge_change_requires_confirmation() -> None:
    client = TestClient(app)
    response = client.post(
        "/v1/knowledge/changesets",
        json={"instruction": "新增一条少件先补发配件的规则"},
    )
    assert response.status_code == 200
    body = response.json()
    assert body["status"] == "preview"
    assert body["knowledge_ids"]


def test_collector_identity_and_heartbeat() -> None:
    client = TestClient(app)
    response = client.post(
        "/v1/platform/events",
        headers={"X-Collector-Id": "collector-test-1", "X-Shop-Id": "shop-test"},
        json={
            "event_id": f"qn-collector-identity-{uuid4()}",
            "platform": "taobao",
            "shop_id": "shop-test",
            "conversation_id": "shop-test.1-buyer.1#collector-test-1",
            "event_type": "message",
            "occurred_at": datetime.now(UTC).isoformat(),
            "collector_id": "collector-test-1",
            "operator_account": "agent-test",
            "buyer_id": "buyer-test",
            "message_text": "collector identity test",
            "payload": {"source": "qianniu_local_collector", "mid": "mid-test-1"},
        },
    )
    assert response.status_code == 200
    assert response.json()["accepted"] is True

    heartbeat = client.post(
        "/v1/platform/collectors/heartbeat",
        headers={"X-Collector-Id": "collector-test-1", "X-Shop-Id": "shop-test"},
        json={
            "collector_id": "collector-test-1",
            "shop_id": "shop-test",
            "operator_account": "agent-test",
            "version": "2.0.0-alpha1",
            "queue_length": 0,
            "memory_status": "hot:new=0",
            "uia_status": "polling",
        },
    )
    assert heartbeat.status_code == 200
    assert heartbeat.json()["accepted"] is True
    assert heartbeat.json()["active_collectors"] >= 1

    collectors = client.get("/v1/platform/collectors")
    assert collectors.status_code == 200
    assert any(item["collector_id"] == "collector-test-1" for item in collectors.json()["items"])


def test_collector_token_is_enforced_when_configured(monkeypatch) -> None:
    monkeypatch.setenv("CS_AGENT_COLLECTOR_TOKEN", "test-token")
    client = TestClient(app)
    body = {
        "event_id": f"qn-collector-token-{uuid4()}",
        "platform": "taobao",
        "shop_id": "shop-test",
        "conversation_id": "shop-test.1-buyer.1#collector-test-1",
        "event_type": "message",
        "occurred_at": datetime.now(UTC).isoformat(),
        "message_text": "token test",
    }
    missing = client.post("/v1/platform/events", json=body)
    assert missing.status_code == 401

    unauthorized = client.post(
        "/v1/platform/events", headers={"X-Collector-Token": "wrong"}, json=body
    )
    assert unauthorized.status_code == 401

    authorized = client.post(
        "/v1/platform/events",
        headers={
            "X-Collector-Token": "test-token",
            "X-Collector-Id": "collector-test-1",
            "X-Shop-Id": "shop-test",
        },
        json=body,
    )
    assert authorized.status_code == 200
    assert authorized.json()["accepted"] is True
