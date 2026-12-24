"""Tool provenance labeling and deterministic retrieval vocabulary coverage."""

from __future__ import annotations

from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.decision.tools import ToolContext, _order_fact_lookup
from cs_agent.knowledge.retrieval import detect_topic, retrieve
from cs_agent.llm.legacy import decision_prompt
from cs_agent.schemas import DecisionRequest, KnowledgeUnit


def _unit(title: str, content: str) -> KnowledgeUnit:
    return KnowledgeUnit(
        knowledge_id=f"kn_{uuid4().hex[:12]}",
        kind="policy",
        title=title,
        trigger=title,
        content=content,
        status="published",
        version=1,
        created_at=datetime.now(UTC),
    )


def test_order_fact_lookup_marks_session_snapshot_and_observed_at():
    conversation = {
        "association_status": "confirmed",
        "facts_by_order": {
            "order-1": {"order": {"kind": "order", "order_id": "order-1", "status": "SHIPPED"}}
        },
        "fact_timestamps": {"order:order-1": "2026-12-24T08:30:00+00:00"},
    }
    context = ToolContext(
        request=DecisionRequest(message="物流到哪了", order_ids=["order-1"]),
        store=None,  # type: ignore[arg-type]
        conversation=conversation,
        order_ids=["order-1"],
        product_ids=[],
        candidates=[],
        image_data_urls=[],
    )
    result = _order_fact_lookup(context)
    assert result is not None
    assert result["source"] == "session_snapshot"
    assert result["observed_at"] == "2026-12-24T08:30:00+00:00"
    assert result["facts"][0]["order_id"] == "order-1"


def test_decision_prompt_does_not_call_tool_results_realtime():
    system, _ = decision_prompt("什么时候发货？", [], {"order_ids": []})
    assert "实时查询" not in system
    assert "会话快照" in system


def test_retrieval_recognizes_size_install_invoice_gift_and_color_terms():
    invoice = _unit("发票开具规则", "支持开具电子普通发票和增值税专用发票")
    gift = _unit("赠品补发规则", "赠品漏发核实后补发")
    install = _unit("安装指导", "安装螺丝和说明书齐全，装不上可预约师傅")
    color = _unit("色差说明", "不同屏幕显示存在轻微色差，属于正常范围")
    units = [invoice, gift, install, color]

    assert detect_topic("发票怎么开") == "invoice"
    assert detect_topic("赠品没送") == "gift"
    assert detect_topic("装不上怎么办") == "installation"
    assert retrieve("发票怎么开", units, limit=1)[0].knowledge_id == invoice.knowledge_id
    assert retrieve("赠品没收到", units, limit=1)[0].knowledge_id == gift.knowledge_id
    assert retrieve("装不上怎么办", units, limit=1)[0].knowledge_id == install.knowledge_id
    assert retrieve("颜色和图片有色差", units, limit=1)[0].knowledge_id == color.knowledge_id
