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
            "renderer_status": "renderer processes=1 scanned_pids=1 events=0",
            "uia_status": "polling",
        },
    )
    assert heartbeat.status_code == 200
    assert heartbeat.json()["accepted"] is True
    assert heartbeat.json()["active_collectors"] >= 1

    collectors = client.get("/v1/platform/collectors")
    assert collectors.status_code == 200
    items = collectors.json()["items"]
    assert any(item["collector_id"] == "collector-test-1" for item in items)
    stored = next(item for item in items if item["collector_id"] == "collector-test-1")
    assert stored["renderer_status"] == "renderer processes=1 scanned_pids=1 events=0"


def test_outbound_operator_reply_is_stored_as_agent_message() -> None:
    client = TestClient(app)
    event_id = f"qn-operator-reply-{uuid4()}"
    response = client.post(
        "/v1/platform/events",
        json={
            "event_id": event_id,
            "platform": "taobao",
            "shop_id": "shop-test",
            "conversation_id": "shop-test.1-buyer.1#operator-reply",
            "event_type": "message",
            "occurred_at": datetime.now(UTC).isoformat(),
            "collector_id": "collector-test-1",
            "operator_account": "agent-test",
            "buyer_id": "buyer-test",
            "message_text": "一个月哦亲亲",
            "payload": {"source": "qianniu_local_collector", "mid": event_id, "direction": "out"},
        },
    )
    assert response.status_code == 200
    session_id = response.json()["session_id"]
    assert session_id

    messages = client.get(f"/v1/sessions/{session_id}/messages")
    assert messages.status_code == 200
    items = messages.json()["items"]
    assert items[-1]["actor_type"] == "agent"
    assert items[-1]["text"] == "一个月哦亲亲"


def test_session_list_contains_latest_push_sequence_for_auto_follow() -> None:
    client = TestClient(app)
    session_id = f"session-{uuid4()}"
    response = client.post(
        "/v1/platform/events",
        json={
            "event_id": f"qn-auto-follow-{uuid4()}",
            "platform": "taobao",
            "shop_id": "shop-test",
            "conversation_id": f"shop-test.1-buyer.1#{session_id}",
            "event_type": "message",
            "occurred_at": datetime.now(UTC).isoformat(),
            "operator_account": "agent-test",
            "buyer_id": "buyer-test",
            "message_text": "auto follow session test",
            "payload": {"source": "qianniu_local_collector"},
        },
    )
    assert response.status_code == 200
    assert response.json()["accepted"] is True

    sessions = client.get("/v1/sessions?limit=1").json()["items"]
    assert sessions
    assert "latest_push_sequence" in sessions[0]
    assert int(sessions[0]["latest_push_sequence"]) >= 0


def test_uia_session_focus_is_resolved_without_scheduling_decision() -> None:
    client = TestClient(app)
    event_id = f"qn-focus-source-{uuid4()}"
    conversation_id = f"shop-test.1-buyer.1#focus-{uuid4().hex[:8]}"
    created = client.post(
        "/v1/platform/events",
        json={
            "event_id": event_id,
            "platform": "taobao",
            "shop_id": "shop-test",
            "conversation_id": conversation_id,
            "event_type": "message",
            "occurred_at": datetime.now(UTC).isoformat(),
            "operator_account": "agent-test",
            "buyer_id": "buyer-focus",
            "message_text": "买家问新疆多久到",
            "payload": {"source": "qianniu_local_collector", "mid": event_id},
        },
    )
    assert created.status_code == 200
    assert created.json()["accepted"] is True

    focused = client.post(
        "/v1/sessions/focus/resolve",
        json={
            "platform": "taobao",
            "shop_id": "shop-test",
            "account_id": "agent-test",
            "conversation_id": conversation_id,
            "hint_text": "买家问新疆多久到",
            "evidence": {"source": "uia_selected_row"},
        },
    )
    assert focused.status_code == 200
    body = focused.json()
    assert body["matched"] is True
    assert body["session_key"] == created.json()["session_key"]
    assert body["candidates"][0]["latest_push_sequence"] >= 0

    hinted = client.post(
        "/v1/sessions/focus/resolve",
        json={
            "platform": "taobao",
            "shop_id": "shop-test",
            "buyer_id": "buyer-focus",
            "hint_text": "买家问新疆多久到",
        },
    )
    assert hinted.status_code == 200
    assert hinted.json()["matched"] is True
    assert hinted.json()["session_id"] == body["session_id"]


def test_uia_focus_does_not_create_backend_session() -> None:
    client = TestClient(app)
    focused = client.post(
        "/v1/sessions/focus/resolve",
        json={
            "platform": "taobao",
            "shop_id": "shop-test",
            "account_id": f"agent-unmatched-{uuid4().hex}",
            "conversation_id": f"shop-test.1-buyer.1#focus-missing-{uuid4().hex}",
            "evidence": {"source": "uia_selected_row"},
        },
    )
    assert focused.status_code == 200
    body = focused.json()
    assert body["matched"] is False
    assert body["session_id"] is None
    assert body["session_key"] is None
    assert body["candidates"] == []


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
