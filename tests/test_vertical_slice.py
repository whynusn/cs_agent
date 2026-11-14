from datetime import UTC, datetime
from io import BytesIO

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
            "event_id": "qn-memory-1",
            "platform": "taobao",
            "shop_id": "shop-test",
            "conversation_id": "shop-test.1-buyer.1#11001",
            "event_type": "message",
            "occurred_at": datetime.now(UTC).isoformat(),
            "message_text": "qn-memory-test",
            "payload": {"source": "qianniu_memory_collector"},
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
