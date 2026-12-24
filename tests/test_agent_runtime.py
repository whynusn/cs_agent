import asyncio
import json
from datetime import UTC, datetime
from uuid import uuid4

from cs_agent.decision.context import selected_facts
from cs_agent.decision.drafting import _load_attachment_images, _safe_remote_attachment_url
from cs_agent.decision.graph import (
    LangGraphDecisionService,
    create_decision_service,
)
from cs_agent.decision.legacy import DecisionService
from cs_agent.llm.gateway import LLMGateway
from cs_agent.llm.legacy import decision_prompt
from cs_agent.schemas import Attachment, DecisionRequest, KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore


def _knowledge(marker: str) -> KnowledgeUnit:
    return KnowledgeUnit(
        knowledge_id=f"kn_{uuid4().hex[:16]}",
        tenant_id="default",
        kind="template",
        title=marker,
        trigger=marker,
        content="实在是很不好意思亲亲，给您带来不好的体验了。这边核实后马上为您处理。",
        notes="测试知识",
        conditions=[marker],
        constraints=[],
        variables=[],
        risk_flags=[],
        status="published",
        source=None,
        version=1,
        created_at=datetime.now(UTC),
    )


def _request(message: str, *, order_ids: list[str] | None = None) -> DecisionRequest:
    return DecisionRequest(
        platform="manual",
        shop_id="shop-test",
        conversation_id=f"conv-{uuid4().hex}",
        message=message,
        order_ids=order_ids or [],
        history=[
            {"actor_type": "customer", "text": "之前反馈过划痕"},
            {"actor_type": "operator", "text": "好的，我先记录"},
        ],
    )


def test_langgraph_runtime_uses_only_published_knowledge(tmp_path):
    store = SQLiteStore(tmp_path / "agent.sqlite3")
    marker = f"唯一触发词-{uuid4().hex}"
    draft_proposal = _knowledge(marker)
    draft_proposal.status = "draft"
    store.add_knowledge(draft_proposal)
    published = _knowledge(f"已发布-{uuid4().hex}")
    store.add_knowledge(published)

    service = LangGraphDecisionService(store)
    result = asyncio.run(service.decide(_request(marker, order_ids=["order-1"])))

    assert published.knowledge_id in result.evidence_ids
    assert draft_proposal.knowledge_id not in result.evidence_ids
    assert result.generation_status == "local_grounded"
    assert result.reply_draft
    assert len(result.recommended_action) <= 5


def test_langgraph_runtime_emits_graph_stages_and_partial(tmp_path):
    store = SQLiteStore(tmp_path / "stages.sqlite3")
    marker = f"阶段测试-{uuid4().hex}"
    store.add_knowledge(_knowledge(marker))
    stages: list[str] = []
    partials: list[dict[str, object]] = []

    async def on_stage(message: str) -> None:
        stages.append(message)

    async def on_partial(data: dict[str, object]) -> None:
        partials.append(data)

    service = LangGraphDecisionService(store)
    result = asyncio.run(
        service.decide(
            _request(marker, order_ids=["order-1"]),
            on_stage=on_stage,
            on_partial=on_partial,
        )
    )
    assert result.reply_draft
    assert any("会话上下文" in item for item in stages)
    assert any("相关知识" in item for item in stages)
    assert partials and partials[0]["recommended_action"]


def test_langgraph_graph_definition_is_linear_and_complete():
    definition = LangGraphDecisionService.graph_definition()
    names = [item["name"] for item in definition["nodes"]]
    assert names == [
        "load_context",
        "retrieve_knowledge",
        "assess_risk",
        "select_evidence",
        "plan_tools",
        "execute_tools",
        "emit_partial",
        "generate_draft",
        "finalize",
    ]
    assert definition["edges"][0] == ["load_context", "retrieve_knowledge"]
    assert definition["edges"][-1] == ["finalize", "__end__"]
    conditional = definition["conditional_edges"]
    assert {
        "source": "plan_tools",
        "true": "execute_tools",
        "false": "emit_partial",
        "condition": "planned_tools 非空",
    } in conditional


def test_decision_prompt_injects_recent_history_and_tool_results():
    _, user = decision_prompt(
        "当前消息",
        [{"knowledge_id": "kn_1", "version": 2, "title": "知识", "kind": "template", "content": "内容",
          "conditions": ["条件"], "constraints": ["约束"], "notes": "备注", "risk_flags": ["high_risk_claim"]}],
        {"order_ids": ["order-1"]},
        history=[{"message_id": "mid-1", "actor_type": "customer", "actor_id": "buyer-secret", "text": "历史消息"}],
        tool_results=[{"tool": "product_cost_query", "status": "ok", "data": {"cost": 128.5}}],
        order_ids=["order-1"],
        product_ids=["product-1"],
        missing_facts=["订单关联未完成"],
        risk_flags=["high_risk_claim"],
        reply_cautions=["先确认图片"],
        attachment_count=1,
    )
    assert "近期对话" in user
    assert "历史消息" in user
    assert "工具结果" in user
    assert "product_cost_query" in user
    payload = json.loads(user)
    assert payload["近期对话"][0]["message_id"] == "mid-1"
    assert "actor_id" not in payload["近期对话"][0]
    assert payload["风险与缺失事实"] == {
        "missing_facts": ["订单关联未完成"],
        "risk_flags": ["high_risk_claim"],
        "reply_cautions": ["先确认图片"],
    }
    assert payload["知识证据"][0]["notes"] == "备注"
    assert payload["知识证据"][0]["version"] == 2
    assert payload["附件"] == {"count": 1, "images_loaded": 0}


def test_decision_prompt_whitelists_conversation_and_selects_current_order_fact():
    conversation = {
        "conversation_id": "conv-secret",
        "platform": "qianniu",
        "shop_id": "shop-secret",
        "buyer_id": "buyer-secret",
        "operator_account": "operator-secret",
        "collector_id": "collector-secret",
        "context_revision": 9,
        "association_status": "confirmed",
        "order_ids": ["order-1"],
        "product_ids": ["sku-1"],
        "facts": {
            "order": {"kind": "order", "order_id": "order-1", "status": "PAID"},
            "logistics": {"kind": "logistics", "order_id": "order-other", "status": "SHIPPED"},
        },
        "last_message": "旧消息",
        "attachments": [{"attachment_id": "att_1", "uri": "https://example.invalid/private"}],
        "customer_profile": {
            "phone": "private",
            "buyer_nick": "昵称",
            "level": "V3",
            "order_count": 5,
            "tags": ["老客", "复购"],
            "address": "private-address",
        },
    }
    _, user = decision_prompt(
        "我的订单怎么样了？",
        [],
        conversation,
        order_ids=["order-1"],
        product_ids=["sku-1"],
    )
    payload = json.loads(user)
    assert payload["会话事实"] == {
        "order_ids": ["order-1"],
        "product_ids": ["sku-1"],
        "association_status": "confirmed",
        "facts": [{"kind": "order", "order_id": "order-1", "status": "PAID"}],
        "customer_profile": {
            "buyer_nick": "昵称",
            "level": "V3",
            "order_count": 5,
            "tags": ["老客", "复购"],
        },
    }
    for forbidden in (
        "conv-secret",
        "shop-secret",
        "buyer-secret",
        "operator-secret",
        "collector-secret",
        "order_other",
        "private",
        "last_message",
    ):
        assert forbidden not in user


def test_context_projection_bounds_fact_fields_and_drops_unknown_keys():
    conversation = {
        "facts_by_order": {
            "order-1": {
                "order": {
                    "kind": "order",
                    "order_id": "order-1",
                    "status": "PAID",
                    "secret": "must-not-leak",
                    "items": [
                        {"product_id": f"sku-{index}", "title": "商品" * 500}
                        for index in range(30)
                    ],
                }
            }
        }
    }
    facts = selected_facts(conversation, ["order-1"])
    assert len(facts) == 1
    assert "secret" not in facts[0]
    assert len(facts[0]["items"]) == 20
    assert len(facts[0]["items"][0]["title"]) == 501
    assert facts[0]["items"][0]["title"].endswith("…")


def test_retrieval_filters_knowledge_by_shop_and_product_scope(tmp_path):
    store = SQLiteStore(tmp_path / "scoped-knowledge.sqlite3")
    marker = f"范围检索-{uuid4().hex}"
    general = _knowledge(marker)
    store.add_knowledge(general)
    other_shop = _knowledge(marker)
    other_shop.shop_ids = ["shop-other"]
    store.add_knowledge(other_shop)
    other_product = _knowledge(marker)
    other_product.product_ids = ["sku-other"]
    store.add_knowledge(other_product)
    matching_product = _knowledge(marker)
    matching_product.product_ids = ["sku-1"]
    store.add_knowledge(matching_product)

    request = DecisionRequest(
        platform="manual",
        shop_id="shop-test",
        conversation_id=f"conv-{uuid4().hex}",
        message=marker,
        order_ids=["order-1"],
        product_ids=["sku-1"],
    )
    result = asyncio.run(LangGraphDecisionService(store).decide(request))
    assert general.knowledge_id in result.evidence_ids
    assert matching_product.knowledge_id in result.evidence_ids
    assert other_shop.knowledge_id not in result.evidence_ids
    assert other_product.knowledge_id not in result.evidence_ids

    unscoped_request = request.model_copy(update={"product_ids": []})
    unscoped_result = asyncio.run(LangGraphDecisionService(store).decide(unscoped_request))
    assert general.knowledge_id in unscoped_result.evidence_ids
    assert matching_product.knowledge_id not in unscoped_result.evidence_ids


def test_retrieval_uses_request_tenant(tmp_path):
    store = SQLiteStore(tmp_path / "tenant-retrieval.sqlite3")
    marker = f"租户知识-{uuid4().hex}"
    other = _knowledge(marker)
    other.tenant_id = "other-tenant"
    store.add_knowledge(other)
    request = DecisionRequest(
        tenant_id="default",
        platform="manual",
        shop_id="shop-test",
        conversation_id=f"conv-{uuid4().hex}",
        message=marker,
        order_ids=["order-1"],
    )
    result = asyncio.run(LangGraphDecisionService(store).decide(request))
    assert other.knowledge_id not in result.evidence_ids

    other_request = request.model_copy(update={"tenant_id": "other-tenant"})
    other_result = asyncio.run(LangGraphDecisionService(store).decide(other_request))
    assert other.knowledge_id in other_result.evidence_ids


def test_attachment_loader_reads_local_upload_and_scoped_file_uri(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_ATTACHMENT_DIR", str(tmp_path))
    upload_id = f"att_{uuid4().hex}"
    (tmp_path / f"{upload_id}.jpg").write_bytes(b"fake-jpeg")
    uploaded = asyncio.run(_load_attachment_images([upload_id]))
    assert uploaded == ["data:image/jpeg;base64,ZmFrZS1qcGVn"]

    local_path = tmp_path / "photo.png"
    local_path.write_bytes(b"fake-png")
    attachment = Attachment(
        attachment_id="platform-image-1",
        content_type="image/png",
        uri=local_path.as_uri(),
    )
    loaded = asyncio.run(_load_attachment_images([attachment.attachment_id], [attachment]))
    assert loaded == ["data:image/png;base64,ZmFrZS1wbmc="]


def test_attachment_loader_rejects_traversal_and_private_remote_urls(tmp_path, monkeypatch):
    monkeypatch.setenv("CS_AGENT_ATTACHMENT_DIR", str(tmp_path))
    outside = tmp_path.parent / f"outside-{uuid4().hex}.jpg"
    outside.write_bytes(b"outside")
    traversal = Attachment(
        attachment_id="platform-outside",
        content_type="image/jpeg",
        uri=outside.as_uri(),
    )
    assert asyncio.run(_load_attachment_images([traversal.attachment_id], [traversal])) == []
    for uri in (
        "http://127.0.0.1/image.jpg",
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.1/image.jpg",
        "http://user:pass@example.com/image.jpg",
        "ftp://example.com/image.jpg",
    ):
        assert asyncio.run(_safe_remote_attachment_url(uri)) is None
    monkeypatch.setenv("CS_AGENT_ATTACHMENT_HOSTS", "cdn.example.invalid")
    assert asyncio.run(_safe_remote_attachment_url("https://other.example.invalid/image.jpg")) is None


def test_action_hints_use_order_and_logistics_facts(tmp_path):
    store = SQLiteStore(tmp_path / "fact-actions.sqlite3")
    conversation_id = f"conv-{uuid4().hex}"
    payload = {
        "conversation_id": conversation_id,
        "platform": "manual",
        "shop_id": "shop-test",
        "association_status": "confirmed",
        "order_ids": ["order-1"],
        "product_ids": ["sku-1"],
        "facts_by_order": {
            "order-1": {
                "order": {
                    "kind": "order",
                    "order_id": "order-1",
                    "status": "PAID",
                    "items": [{"product_id": "sku-1", "title": "实木床"}],
                },
                "logistics": {
                    "kind": "logistics",
                    "order_id": "order-1",
                    "company": "测试快递",
                    "status": "SHIPPED",
                    "mail_no": "",
                    "nodes": [{"time": "2026-12-24 10:00", "description": "已揽收"}],
                },
            }
        },
    }
    store.connection.execute(
        """
        INSERT INTO conversations
            (platform, shop_id, account_id, conversation_id, revision, payload)
        VALUES (?, ?, ?, ?, ?, ?)
        """,
        (
            "manual",
            "shop-test",
            "",
            conversation_id,
            1,
            json.dumps(payload, ensure_ascii=False),
        ),
    )
    store.connection.commit()
    request = DecisionRequest(
        platform="manual",
        shop_id="shop-test",
        conversation_id=conversation_id,
        message="物流到哪了",
        order_ids=["order-1"],
    )
    for service in (LangGraphDecisionService(store), DecisionService(store)):
        result = asyncio.run(service.decide(request))
        assert result.recommended_action == "同步物流"
        steps = "\n".join(result.action_steps)
        assert "当前订单事实" in steps and "PAID" in steps
        assert "已获取物流事实" in steps and "测试快递" in steps
        assert "SHIPPED" in steps and "1 条节点" in steps


def test_decision_prompt_trims_context_to_budget_but_keeps_core_facts(monkeypatch):
    monkeypatch.setenv("CS_AGENT_CONTEXT_MAX_CHARS", "1800")
    history = [
        {
            "message_id": f"m-{index}",
            "actor_type": "customer",
            "text": f"历史消息-{index}-" + "内容" * 80,
        }
        for index in range(12)
    ]
    evidence = [
        {
            "knowledge_id": "kn_1",
            "version": 1,
            "title": "知识",
            "kind": "template",
            "content": "规则内容" * 1000,
            "conditions": ["条件"],
            "constraints": ["约束"],
            "notes": "备注",
            "variables": [],
            "risk_flags": [],
        },
        {"knowledge_id": "kn_2", "version": 1, "title": "次要知识", "kind": "template", "content": "次要"},
    ]
    conversation = {
        "facts_by_order": {
            "order-1": {
                "order": {
                    "kind": "order",
                    "order_id": "order-1",
                    "status": "PAID",
                    "items": [{"product_id": "sku-1", "title": "测试商品" * 200}],
                }
            }
        }
    }
    _, user = decision_prompt(
        "当前问题",
        evidence,
        conversation,
        history=history,
        order_ids=["order-1"],
        missing_facts=["缺失事实"],
        risk_flags=["high_risk_claim"],
    )
    assert len(user) <= 1800
    payload = json.loads(user)
    assert payload["客户消息"] == "当前问题"
    assert payload["风险与缺失事实"]["missing_facts"] == ["缺失事实"]
    assert payload["风险与缺失事实"]["risk_flags"] == ["high_risk_claim"]
    assert payload["会话事实"]["facts"][0]["status"] == "PAID"
    assert len(payload["近期对话"]) < 12
    assert len(payload["知识证据"]) == 1
    assert payload["知识证据"][0]["content"].endswith("…")


def test_decision_prompt_truncates_oversized_customer_message(monkeypatch):
    monkeypatch.setenv("CS_AGENT_CONTEXT_MAX_CHARS", "500")
    _, user = decision_prompt("很长" * 1000, [], {}, history=[], tool_results=[])
    assert len(user) <= 500
    payload = json.loads(user)
    assert payload["客户消息"].endswith("…")
    assert len(payload["客户消息"]) < 500


def test_follow_up_retrieval_uses_recent_customer_history(tmp_path):
    store = SQLiteStore(tmp_path / "retrieval-history.sqlite3")
    knowledge = KnowledgeUnit(
        knowledge_id=f"kn_{uuid4().hex[:16]}",
        tenant_id="default",
        kind="template",
        title="商品划痕处理",
        trigger="划痕 破损",
        content="实在是很不好意思亲亲，这边核实后为您处理。",
        conditions=["客户反馈商品划痕或破损"],
        constraints=["不得直接承诺金额"],
        notes="确认破损范围",
        risk_flags=[],
        status="published",
        created_at=datetime.now(UTC),
    )
    store.add_knowledge(knowledge)
    request = DecisionRequest(
        platform="manual",
        shop_id="shop-test",
        conversation_id=f"conv-{uuid4().hex}",
        message="怎么处理",
        order_ids=["order-1"],
        history=[{"actor_type": "customer", "text": "床收到时有划痕"}],
    )
    result = asyncio.run(LangGraphDecisionService(store).decide(request))
    assert knowledge.knowledge_id in result.evidence_ids


def test_fact_mismatch_is_reported_as_missing_fact(tmp_path):
    store = SQLiteStore(tmp_path / "fact-mismatch.sqlite3")
    conversation_id = f"conv-{uuid4().hex}"
    store.connection.execute(
        "INSERT INTO conversations (conversation_id, revision, payload) VALUES (?, ?, ?)",
        (
            conversation_id,
            1,
            json.dumps(
                {
                    "conversation_id": conversation_id,
                    "association_status": "confirmed",
                    "order_ids": ["order-1"],
                    "facts": {"order": {"kind": "order", "order_id": "order-2", "status": "PAID"}},
                }
            ),
        ),
    )
    store.connection.commit()
    marker = f"破损处理-{uuid4().hex}"
    store.add_knowledge(_knowledge(marker))
    request = DecisionRequest(
        platform="manual",
        shop_id="shop-test",
        conversation_id=conversation_id,
        message=marker,
        order_ids=["order-1"],
    )
    result = asyncio.run(LangGraphDecisionService(store).decide(request))
    assert "当前订单事实缺失" in result.missing_facts
    assert result.decision == "ask"


def test_stale_conversation_attachment_does_not_block_llm_on_text_turn(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "stale-attachment.sqlite3")
    marker = f"附件后续文本-{uuid4().hex}"
    store.add_knowledge(_knowledge(marker))
    store.set_setting("llm.enabled", "true")
    store.set_setting("llm.provider", "openai_compatible")
    store.set_setting("llm.model", "test-model")
    store.set_setting("llm.base_url", "http://example.invalid/v1")
    conversation_id = f"conv-{uuid4().hex}"
    store.connection.execute(
        "INSERT INTO conversations (conversation_id, revision, payload) VALUES (?, ?, ?)",
        (
            conversation_id,
            1,
            json.dumps(
                {
                    "conversation_id": conversation_id,
                    "attachments": [{"attachment_id": "att_old", "content_type": "image/jpeg", "uri": "x"}],
                    "order_ids": ["order-1"],
                }
            ),
        ),
    )
    store.connection.commit()

    async def fake_complete(self, *, system, user, capability="decision", purpose="decision"):
        return "模型生成的草稿"

    monkeypatch.setattr(LLMGateway, "complete_with_legacy_fallback", fake_complete)
    request = DecisionRequest(
        platform="manual",
        shop_id="shop-test",
        conversation_id=conversation_id,
        message=marker,
        order_ids=["order-1"],
    )
    result = asyncio.run(LangGraphDecisionService(store).decide(request))
    assert result.generation_status == "llm_grounded"
    assert result.reply_draft == "模型生成的草稿"
    assert not any(signal.code == "ATTACHMENT_REVIEW_REQUIRED" for signal in result.operator_signals)


def test_factory_selects_langgraph_by_default_and_supports_legacy(tmp_path, monkeypatch):
    store = SQLiteStore(tmp_path / "factory.sqlite3")
    monkeypatch.delenv("CS_AGENT_AGENT_RUNTIME", raising=False)
    assert isinstance(create_decision_service(store), LangGraphDecisionService)

    monkeypatch.setenv("CS_AGENT_AGENT_RUNTIME", "legacy")
    assert isinstance(create_decision_service(store), DecisionService)
