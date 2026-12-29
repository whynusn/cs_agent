"""Image reachability fallbacks and order/logistics snapshot freshness."""

from __future__ import annotations

import asyncio
import base64
import io
import json
from datetime import UTC, datetime, timedelta
from uuid import uuid4

from fastapi.testclient import TestClient
from PIL import Image

from cs_agent.decision.drafting import (
    _attachment_allowed_ports,
    _attachment_auth_headers,
    _load_attachment_images,
    _safe_remote_attachment_url,
)
from cs_agent.decision.fact_source import fact_freshness_cautions
from cs_agent.decision.hybrid import HybridDecisionService
from cs_agent.llm.gateway import LLMGateway
from cs_agent.llm.legacy import decision_prompt
from cs_agent.main import app
from cs_agent.schemas import Attachment, DecisionRequest, KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore


def test_attachment_auth_headers_and_port_policy(tmp_path, monkeypatch):
    monkeypatch.setenv(
        "CS_AGENT_ATTACHMENT_AUTH_HEADERS",
        json.dumps({"Authorization": "Bearer signed-token", "Cookie": "sid=abc"}),
    )
    assert _attachment_auth_headers() == {
        "Authorization": "Bearer signed-token",
        "Cookie": "sid=abc",
    }
    monkeypatch.setenv("CS_AGENT_ATTACHMENT_AUTH_HEADERS", "Authorization=Bearer x;Cookie=sid=1")
    assert _attachment_auth_headers() == {"Authorization": "Bearer x", "Cookie": "sid=1"}

    monkeypatch.setenv("CS_AGENT_ATTACHMENT_ALLOWED_PORTS", "80,443,8443")
    assert 8443 in _attachment_allowed_ports()
    assert 22 not in _attachment_allowed_ports()

    monkeypatch.setenv("CS_AGENT_ATTACHMENT_HOSTS", "cdn.example.com,127.0.0.1")
    monkeypatch.setenv("CS_AGENT_ATTACHMENT_ALLOW_PRIVATE_HOSTS", "true")
    assert asyncio.run(_safe_remote_attachment_url("http://127.0.0.1:8443/photo.jpg"))
    assert asyncio.run(_safe_remote_attachment_url("http://evil.example.com/photo.jpg")) is None
    assert asyncio.run(_safe_remote_attachment_url("http://127.0.0.1:22/photo.jpg")) is None


def test_collector_attachment_upload_binds_event_attachment_id(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_ATTACHMENT_DIR", str(tmp_path / "attachments"))
    client = TestClient(app)
    attachment_id = f"att_{uuid4().hex[:12]}"
    response = client.post(
        f"/v1/attachments/{attachment_id}",
        files={"file": ("photo.jpg", b"\xff\xd8\xff\xe0test", "image/jpeg")},
    )
    assert response.status_code == 200
    assert response.json()["attachment_id"] == attachment_id
    assert response.json()["size"] == 8
    urls = asyncio.run(_load_attachment_images(
        [attachment_id], [Attachment(attachment_id=attachment_id, content_type="image/jpeg", uri="")]
    ))
    assert len(urls) == 1
    assert urls[0].startswith("data:image/jpeg;base64,")

    bad = client.post(
        "/v1/attachments/not-an-attachment",
        files={"file": ("photo.jpg", b"x", "image/jpeg")},
    )
    assert bad.status_code == 400


def test_large_attachment_image_is_downscaled_before_prompt(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_ATTACHMENT_DIR", str(tmp_path / "attachments"))
    root = tmp_path / "attachments"
    root.mkdir(parents=True)
    source = Image.new("RGB", (2400, 1600), (120, 140, 160))
    original = io.BytesIO()
    source.save(original, format="JPEG", quality=95)
    original_bytes = original.getvalue()
    (root / "att_large.jpg").write_bytes(original_bytes)

    urls = asyncio.run(_load_attachment_images(
        ["att_large"],
        [Attachment(attachment_id="att_large", content_type="image/jpeg", uri="")],
    ))
    assert len(urls) == 1
    assert urls[0].startswith("data:image/jpeg;base64,")
    encoded = urls[0].split(",", 1)[1]
    compressed = base64.b64decode(encoded)
    decoded = Image.open(io.BytesIO(compressed))
    assert max(decoded.size) <= 1280
    assert len(compressed) < len(original_bytes)


def test_unreachable_image_still_runs_llm_and_surfaces_warning(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "image-unavailable.sqlite3")
    store.save_llm_endpoint({
        "endpoint_id": "ep-image",
        "name": "image",
        "provider": "openai_compatible",
        "base_url": "http://image.test/v1",
        "model": "test-model",
        "capabilities": ["decision"],
        "priority": 1,
        "max_concurrency": 1,
        "timeout_ms": 500,
        "privacy_class": "local",
        "enabled": True,
    })
    marker = f"破损图片-{uuid4().hex}"
    store.add_knowledge(KnowledgeUnit.model_validate({
        "knowledge_id": f"kn-{uuid4().hex}",
        "title": "做工瑕疵回复",
        "content": "很抱歉给您带来困扰，我们先核实照片再为您处理。",
        "trigger": "破损",
        "kind": "template",
            "status": "published",
            "risk_flags": [],
            "created_at": datetime.now(UTC).isoformat(),
        }))

    async def _no_images(*args, **kwargs):
        return []

    async def fake_complete(self, *, system, user, capability="decision", purpose="decision"):
        return "很抱歉，我们先核实情况后再为您处理。"

    monkeypatch.setattr("cs_agent.decision.hybrid._load_attachment_images", _no_images)
    monkeypatch.setattr(LLMGateway, "complete_with_legacy_fallback", fake_complete)
    request = DecisionRequest(
        platform="manual",
        shop_id="shop-image",
        conversation_id="conv-image",
        message=marker,
        attachment_ids=["att_unreachable"],
        attachments=[Attachment(
            attachment_id="att_unreachable",
            content_type="image/jpeg",
            uri="https://cdn.example.com/private.jpg",
        )],
    )
    result = asyncio.run(HybridDecisionService(store).decide(request))
    assert result.generation_status == "llm_grounded"
    assert any(signal.code == "IMAGE_UNAVAILABLE" for signal in result.operator_signals)
    assert any("图片未能加载" in item for item in result.missing_facts)
    assert any("人工核对原图" in item for item in result.reply_cautions)


def test_fact_freshness_cautions_and_prompt_injection():
    stale = (datetime.now(UTC) - timedelta(hours=2)).isoformat()
    fresh = datetime.now(UTC).isoformat()
    conversation = {
        "facts_by_order": {
            "order-1": {
                "order": {"kind": "order", "order_id": "order-1", "status": "已发货", "observed_at": stale},
                "logistics": {"kind": "logistics", "order_id": "order-1", "status": "运输中", "observed_at": fresh},
            }
        }
    }
    cautions = fact_freshness_cautions(conversation)
    assert len(cautions) == 1
    assert "订单快照" in cautions[0] and "可能过期" in cautions[0]

    _, user = decision_prompt("什么时候到？", [], conversation, order_ids=["order-1"])
    payload = json.loads(user)
    assert any("可能过期" in item for item in payload["风险与缺失事实"]["reply_cautions"])
