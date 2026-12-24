"""Legacy single-pass decision runtime retained behind the LangGraph default."""

from __future__ import annotations

import logging
from collections.abc import Awaitable, Callable

from cs_agent.core.logging import log_event
from cs_agent.decision.context import (
    fact_consistency_issues,
    has_order_intent,
    knowledge_evidence,
    retrieval_query,
    selected_facts,
)
from cs_agent.decision.drafting import (
    _REPLY_KINDS,
    _action_steps,
    _clarifying_reply,
    _clean_reply,
    _load_attachment_images,
    _local_reply_variants,
    _recommended_action,
    _reply_cautions,
    _split_replies,
    _topic,
)
from cs_agent.knowledge.retrieval import retrieve
from cs_agent.llm.gateway import LLMGateway
from cs_agent.llm.legacy import LLMService, decision_prompt
from cs_agent.schemas import DecisionRequest, DecisionResponse, KnowledgeUnit, OperatorSignal
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)


class DecisionService:
    """Assemble a grounded local recommendation before remote model generation."""

    def __init__(self, store: SQLiteStore) -> None:
        self.store = store
        self.llm_gateway = LLMGateway.for_store(store)

    async def decide(
        self,
        request: DecisionRequest,
        *,
        on_stage: Callable[[str], Awaitable[None]] | None = None,
        on_token: Callable[[str], Awaitable[None]] | None = None,
        on_partial: Callable[[dict[str, object]], Awaitable[None]] | None = None,
    ) -> DecisionResponse:
        """Build a deterministic, evidence-linked recommendation."""

        conversation = (
            self.store.get_conversation(
                request.conversation_id,
                platform=request.platform,
                shop_id=request.shop_id,
                account_id=request.account_id,
            )
            or {}
        )
        if getattr(request, "restrict_order_ids", False):
            order_ids = [str(item).strip() for item in request.order_ids if str(item).strip()]
        else:
            order_ids = [
                str(item) for item in (request.order_ids or conversation.get("order_ids", []))
            ]
        conversation_product_ids = [str(item) for item in (conversation.get("product_ids") or [])]
        product_ids = list(dict.fromkeys([*request.product_ids, *conversation_product_ids]))
        units = self.store.list_knowledge(
            tenant_id=request.tenant_id,
            status="published",
            shop_id=request.shop_id,
            product_ids=product_ids,
        )
        facts = selected_facts(conversation, order_ids)
        candidates = retrieve(retrieval_query(request.message, request.history, facts), units, limit=5)
        if on_stage:
            await on_stage("已读取内部上下文")
        signals: list[OperatorSignal] = []
        missing_facts: list[str] = []
        risk_flags: set[str] = set()
        log_event(
            LOGGER,
            logging.INFO,
            "decision.context.assembled",
            conversation_id=request.conversation_id,
            candidate_count=len(candidates),
            order_count=len(order_ids),
            attachment_count=len(request.attachment_ids),
        )
        if len(order_ids) > 1 or (not order_ids and has_order_intent(request.message)):
            missing_facts.append("订单关联未完成")
            signals.append(
                OperatorSignal(
                    kind="report", code="ORDER_LINK_REQUIRED", severity="warning",
                    message="系统未完成订单关联，请检查平台接入层或会话上下文。", requires_ack=True,
                )
            )
        for issue in fact_consistency_issues(conversation, order_ids):
            if issue not in missing_facts:
                missing_facts.append(issue)
        if request.attachment_ids:
            signals.append(
                OperatorSignal(
                    kind="report", code="ATTACHMENT_REVIEW_REQUIRED", severity="warning",
                    message="请先判断附件是聊天截图还是商品细节图；聊天截图不能替代商品问题取证。", requires_ack=True,
                )
            )
        primary = candidates[:3]
        for unit in primary:
            risk_flags.update(unit.risk_flags)
        amount_candidate = any(
            unit.kind in {"template", "rule", "parameter"} and "补偿" in unit.content
            for unit in primary
        )
        if "high_risk_claim" in risk_flags:
            signals.append(
                OperatorSignal(
                    kind="present", code="KNOWLEDGE_REVIEW_REQUIRED", severity="high",
                    message="命中的知识包含高风险表述，发送前需要人工复核。", requires_ack=True,
                )
            )
        if on_stage:
            await on_stage(f"已筛选 {len(candidates)} 条相关知识")

        reply_sources = [unit for unit in candidates if unit.kind in _REPLY_KINDS]
        best = reply_sources[0] if reply_sources else (candidates[0] if candidates else None)
        generation_candidates = reply_sources[:3]
        has_attachment = bool(request.attachment_ids)
        image_data_urls = await _load_attachment_images(request.attachment_ids, request.attachments)
        if image_data_urls:
            # Image-only input has no OCR text for lexical retrieval. Keep the
            # reviewed workmanship template available so the vision model can
            # ground its response in the intended customer-service style.
            image_templates = [
                unit for unit in units
                if unit.kind == "template" and any(token in f"{unit.title} {unit.trigger}" for token in ("做工", "瑕疵", "破损"))
            ]
            image_templates.sort(key=lambda unit: ("做工不精细" not in unit.title, unit.title))
            merged: list[KnowledgeUnit] = []
            seen_ids: set[str] = set()
            for unit in [*image_templates, *candidates]:
                if unit.knowledge_id in seen_ids:
                    continue
                seen_ids.add(unit.knowledge_id)
                merged.append(unit)
            candidates = merged[:8]
            # Recompute the evidence selection after injecting the image-only
            # templates; otherwise `best` would still point to the generic
            # lexical match chosen before the merge.
            primary = candidates[:3]
            risk_flags = {flag for unit in primary for flag in unit.risk_flags}
            amount_candidate = any(
                unit.kind in {"template", "rule", "parameter"} and "补偿" in unit.content
                for unit in primary
            )
            reply_sources = [unit for unit in candidates if unit.kind in _REPLY_KINDS]
            best = reply_sources[0] if reply_sources else (candidates[0] if candidates else None)
            generation_candidates = reply_sources[:3]

        if "high_risk_claim" in risk_flags and not any(
            signal.code == "KNOWLEDGE_REVIEW_REQUIRED" for signal in signals
        ):
            signals.append(
                OperatorSignal(
                    kind="present", code="KNOWLEDGE_REVIEW_REQUIRED", severity="high",
                    message="命中的知识包含高风险表述，发送前需要人工复核。", requires_ack=True,
                )
            )

        # The deterministic recommendation is available before any remote model call.
        # Emit it as a separate structured event so the operator can start reading and
        # acting while the customer-facing draft is still being generated.
        if on_partial:
            await on_partial(
                {
                    "recommended_action": _recommended_action(request, best, order_ids, facts),
                    "action_steps": _action_steps(request, best, order_ids, facts),
                    "internal_checks": missing_facts,
                }
            )

        reply_draft = _clean_reply(best.content if best and best.kind in _REPLY_KINDS else None)
        reply_drafts = _local_reply_variants(reply_draft, request.reply_count) if reply_draft else []
        generation_status = "local_grounded"
        model_name: str | None = None
        streamed_text = ""
        if (generation_candidates or image_data_urls) and (not has_attachment or image_data_urls):
            llm_config = LLMService(self.store).config()
            legacy_enabled = llm_config.enabled and llm_config.provider != "none"
            multi_endpoints_enabled = bool(self.store.list_llm_endpoints(enabled_only=True))
            if multi_endpoints_enabled or legacy_enabled:
                try:
                    system, user = decision_prompt(
                        request.message,
                        knowledge_evidence(generation_candidates),
                        conversation,
                        request.reply_count,
                        image_data_urls,
                        history=[item.model_dump() for item in request.history],
                        order_ids=order_ids,
                        product_ids=product_ids,
                        missing_facts=missing_facts,
                        risk_flags=sorted(risk_flags),
                        reply_cautions=_reply_cautions(
                            primary, order_ids, has_attachment, _topic(request.message, best), None
                        ),
                        attachment_count=len(request.attachment_ids),
                        history_summary=request.history_summary,
                    )
                    if on_stage:
                        await on_stage("开始生成客服可读草稿")
                    gateway = self.llm_gateway
                    if on_token:
                        async for delta in gateway.stream_with_legacy_fallback(system=system, user=user):
                            streamed_text += delta
                            await on_token(delta)
                        reply_drafts = _split_replies(streamed_text, request.reply_count)
                        reply_draft = reply_drafts[0] if reply_drafts else None
                    else:
                        text = await gateway.complete_with_legacy_fallback(system=system, user=user)
                        reply_drafts = _split_replies(text, request.reply_count)
                        reply_draft = reply_drafts[0] if reply_drafts else None
                    if reply_draft:
                        generation_status = "llm_grounded"
                        model_name = gateway.last_model_name or llm_config.model
                    if on_stage:
                        await on_stage("客服草稿生成完成")
                except Exception as exc:  # noqa: BLE001 - retain deterministic fallback
                    signals.append(
                        OperatorSignal(
                            kind="report", code="LLM_FALLBACK", severity="warning",
                            message="模型端点暂不可用，已回退到本地草稿。",
                        )
                    )
                    log_event(LOGGER, logging.WARNING, "decision.llm_fallback", error_type=type(exc).__name__)
        if not reply_draft:
            reply_draft = _clarifying_reply(request, order_ids)
        if not reply_drafts:
            reply_drafts = _local_reply_variants(reply_draft, request.reply_count)
        if on_token and not streamed_text and reply_draft:
            for index in range(0, len(reply_draft), 12):
                await on_token(reply_draft[index : index + 12])
        if amount_candidate and "补偿" in reply_draft:
            signals.append(
                OperatorSignal(
                    kind="present", code="MANUAL_AMOUNT_REQUIRED", severity="warning",
                    message="如果方案涉及补偿，请填写已授权的实际金额。", requires_ack=True,
                )
            )
        if reply_draft:
            signals.append(
                OperatorSignal(
                    kind="present", code="REPLY_DRAFT_READY", severity="info",
                    message="已生成客户可读草稿，请完成上方确认项后发送。",
                )
            )
        context_revision = (
            request.context_revision
            if request.context_revision is not None
            else int(conversation.get("context_revision", 0))
        )
        if not candidates:
            return DecisionResponse(
                decision="ask", reply_draft=reply_draft, reply_drafts=reply_drafts,
                recommended_action=_recommended_action(request, None, order_ids, facts),
                action_steps=_action_steps(request, None, order_ids, facts),
                reply_cautions=_reply_cautions([], order_ids, has_attachment, _topic(request.message, None), reply_draft),
                evidence_ids=[], missing_facts=missing_facts,
                risk_flags=["no_evidence"], operator_signals=signals,
                knowledge_snapshot="sqlite-local", context_revision=context_revision,
                model_name=model_name, generation_status=generation_status,
            )
        reply_cautions = _reply_cautions(primary, order_ids, has_attachment, _topic(request.message, best), reply_draft)
        output_risks = sorted(
            flag for flag in risk_flags
            if flag != "requires_verified_slot" or any("占位" in caution or "真实物流" in caution for caution in reply_cautions)
        )
        return DecisionResponse(
            decision="present" if reply_draft and not missing_facts else "ask",
            reply_draft=reply_draft, reply_drafts=reply_drafts,
            recommended_action=_recommended_action(request, best, order_ids, facts),
            action_steps=_action_steps(request, best, order_ids, facts),
            reply_cautions=reply_cautions,
            evidence_ids=[unit.knowledge_id for unit in candidates],
            missing_facts=missing_facts,
            risk_flags=output_risks, operator_signals=signals,
            knowledge_snapshot="sqlite-local", context_revision=context_revision,
            model_name=model_name, generation_status=generation_status,
        )
