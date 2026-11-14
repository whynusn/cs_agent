"""Local context assembly and operator-signal generation."""

from __future__ import annotations

import base64
import logging
import mimetypes
import re
from collections.abc import Awaitable, Callable
from pathlib import Path

from cs_agent.core.logging import log_event
from cs_agent.schemas import DecisionRequest, DecisionResponse, KnowledgeUnit, OperatorSignal
from cs_agent.services.llm import LLMService, decision_prompt
from cs_agent.services.llm_gateway import LLMGateway
from cs_agent.services.retrieval import retrieve
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)
_REPLY_KINDS = {"template", "rule", "policy", "fact"}


def _clean_reply(text: str | None) -> str | None:
    """Keep only customer-facing text from a model or imported template."""

    if not text:
        return None
    value = text.replace("```text", "").replace("```", "").strip()
    value = re.sub(r"^\s*(?:\*\*)?(?:回复草稿|客户回复|建议回复)(?:\*\*)?\s*[:：]?\s*", "", value, flags=re.I)
    for marker in ("---", "需人工确认", "待人工确认", "处理要点", "内部备注", "说明：", "说明:"):
        if marker in value:
            value = value.split(marker, 1)[0].rstrip()
    lines = []
    for line in value.splitlines():
        line = line.strip().lstrip("> ").replace("**", "")
        if not line or re.match(r"^(?:回复草稿|处理要点|人工确认)\s*[:：]?\s*$", line):
            continue
        lines.append(line)
    value = " ".join(lines).strip()
    # Customer-facing drafts must never expose authoring placeholders from a
    # reviewed template. Keep the approved slot wording until an operator
    # replaces XX with the authorized amount.
    value = value.replace("{问题确认或责任说明}", "出厂的时候确实没有做好")
    value = value.replace("{仅在事实已确认时填写影响或处理结论}", "您放心，这个不影响使用的")
    value = value.replace("{已授权金额}", "XX")
    # Remove internal ticket-style acknowledgements that sound unnatural to a
    # buyer and replace them with the reviewed customer-facing responsibility
    # wording.
    value = re.sub(
        r"(?:面子工程、)?做工不精细(?:这个问题)?我们认[，。]?",
        "出厂的时候确实没有做好，这是我们的问题。",
        value,
    )
    value = re.sub(
        r"您说的做工不精细(?:这块)?我们收到了[，。]?",
        "出厂的时候确实没有做好，这是我们的问题。",
        value,
    )
    value = value.replace("做工不精细这个问题我们认", "出厂的时候确实没有做好，这是我们的问题")
    return value or None


def _split_replies(text: str | None, count: int) -> list[str]:
    """Parse marked model output while tolerating a provider returning one draft."""
    cleaned = (text or "").strip()
    if not cleaned:
        return []
    parts = re.split(r"\s*\[版本\s*\d+\]\s*", cleaned)
    parts = [_clean_reply(part) for part in parts if _clean_reply(part)]
    if not parts:
        one = _clean_reply(cleaned)
        parts = [one] if one else []
    if count <= 1:
        return parts[:1]
    return (parts + [parts[-1]] * count)[:count] if parts else []


def _local_reply_variants(reply: str, count: int) -> list[str]:
    """Keep deterministic fallback useful when no model endpoint is configured."""
    if count <= 1:
        return [reply]
    variants = [reply]
    openings = ("实在是很不好意思亲亲，", "亲亲，真的很不好意思，", "很抱歉给您带来困扰亲亲，")
    body = re.sub(r"^(?:实在是很不好意思亲亲，|亲亲，真的很不好意思，|很抱歉给您带来困扰亲亲，)", "", reply)
    for opening in openings:
        candidate = opening + body
        if candidate not in variants:
            variants.append(candidate)
        if len(variants) >= count:
            break
    return (variants + [reply] * count)[:count]


def _load_uploaded_images(attachment_ids: list[str]) -> list[str]:
    """Load only locally uploaded images; platform URLs remain review signals."""
    root = Path("data/attachments")
    urls: list[str] = []
    for attachment_id in attachment_ids[:4]:
        if not re.fullmatch(r"att_[0-9a-f]{32}", attachment_id):
            continue
        matches = list(root.glob(f"{attachment_id}.*"))
        if not matches:
            continue
        path = matches[0]
        content_type = mimetypes.guess_type(path.name)[0] or "image/jpeg"
        encoded = base64.b64encode(path.read_bytes()).decode("ascii")
        urls.append(f"data:{content_type};base64,{encoded}")
    return urls


def _topic(text: str, unit: KnowledgeUnit | None) -> str:
    value = f"{text} {(unit.title if unit else '')} {(unit.content if unit else '')}"
    if any(token in value for token in ("少件", "配件", "五金", "缺少")):
        return "配件缺失"
    if any(token in value for token in ("物流", "发货", "到货", "中转", "快递")):
        return "物流时效"
    if any(token in value for token in ("划痕", "掉漆", "破损", "磕碰", "损坏")):
        return "商品破损"
    if any(token in value for token in ("退货", "退款", "退换")):
        return "退换货"
    return "售后问题"


def _recommended_action(request: DecisionRequest, best: KnowledgeUnit | None, order_ids: list[str]) -> str:
    topic = _topic(request.message, best)
    prefix = "检查系统是否已关联唯一订单；" if len(order_ids) != 1 else ""
    if any(token in request.message for token in ("图片", "照片")):
        return prefix + "先查看清晰图片并确认破损位置和程度，不要直接套用轻微破损话术。"
    if topic == "配件缺失":
        return prefix + "核对缺少的配件和数量，确认订单后优先补发，补发运费由商家承担。"
    if topic == "物流时效":
        return prefix + "先查询真实物流节点，再按平台返回的节点和预计时效回复客户。"
    if topic == "商品破损":
        return prefix + "先确认破损程度；轻微划痕或掉漆先提供修复方案，再按授权范围处理补偿。"
    if topic == "退换货":
        return prefix + "先确认问题和订单状态，再根据售后规则判断补救、换货或退货路径。"
    if best:
        content = re.split(r"[。；;]", best.content, maxsplit=1)[0].strip()
        return prefix + f"按“{best.title}”执行：{content}。"
    return prefix + "先补充问题类型和订单信息，再给出处理方案。"


def _action_steps(request: DecisionRequest, best: KnowledgeUnit | None, order_ids: list[str]) -> list[str]:
    steps: list[str] = []
    if len(order_ids) != 1:
        steps.append("检查系统是否已关联当前消息对应的唯一订单。")
    if request.attachment_ids:
        steps.append("查看客户图片或附件，确认问题类型和严重程度。")
    topic = _topic(request.message, best)
    if any(token in request.message for token in ("图片", "照片")):
        if not request.attachment_ids:
            steps.append("请先获取并查看清晰图片，再判断是否适用破损规则。")
    elif topic == "配件缺失":
        steps.append("核对缺少的配件名称和数量，确认后发起补发。")
    elif topic == "物流时效":
        steps.append("查询真实物流节点，只引用平台或物流返回的信息。")
    elif topic == "商品破损":
        steps.append("区分轻微外观问题和结构性损坏，再选择对应规则。")
    elif best:
        steps.append(f"适用知识：{best.title}。")
    return steps


def _clarifying_reply(request: DecisionRequest, order_ids: list[str]) -> str:
    needs_photo = any(token in request.message for token in ("图片", "照片", "破损", "划痕"))
    if needs_photo:
        return "麻烦您上传一张能看清问题位置和范围的照片，我核实后马上为您处理。"
    return "我先帮您核实具体情况，请稍等，确认后给您明确的处理方案。"


def _reply_cautions(
    candidates: list[KnowledgeUnit], order_ids: list[str], has_attachment: bool, topic: str, reply_draft: str | None
) -> list[str]:
    cautions: list[str] = []
    if has_attachment:
        cautions.append("先查看图片或附件；无法判断严重程度时转人工。")
    elif topic == "商品破损" and any(token in reply_draft for token in ("图片", "照片")):
        cautions.append("先获取并查看清晰图片，确认严重程度后再发送。")
    if topic == "物流时效" and any("requires_verified_slot" in unit.risk_flags for unit in candidates):
        cautions.append("只能填写和引用真实物流节点、地点和预计时效。")
    elif reply_draft and ("XX" in reply_draft or "补偿" in reply_draft) and any(
        "requires_verified_slot" in unit.risk_flags or "XX" in unit.content for unit in candidates
    ):
        cautions.append("如果涉及补偿，先替换为已授权的实际金额。")
    if any("action_evidence_required" in unit.risk_flags for unit in candidates):
        cautions.append("确认补发、联系物流等动作已经实际执行，不要提前承诺。")
    return cautions


class DecisionService:
    """Assemble a grounded local recommendation before remote model generation."""

    def __init__(self, store: SQLiteStore) -> None:
        self.store = store

    async def decide(
        self,
        request: DecisionRequest,
        *,
        on_stage: Callable[[str], Awaitable[None]] | None = None,
        on_token: Callable[[str], Awaitable[None]] | None = None,
        on_partial: Callable[[dict[str, object]], Awaitable[None]] | None = None,
    ) -> DecisionResponse:
        """Build a deterministic, evidence-linked recommendation."""

        units = self.store.list_knowledge(status="published")
        candidates = retrieve(request.message, units, limit=5)
        if on_stage:
            await on_stage("已读取内部上下文")
        conversation = self.store.get_conversation(request.conversation_id) or {}
        order_ids = request.order_ids or conversation.get("order_ids", [])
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
        if len(order_ids) != 1:
            missing_facts.append("订单关联未完成")
            signals.append(
                OperatorSignal(
                    kind="report", code="ORDER_LINK_REQUIRED", severity="warning",
                    message="系统未完成订单关联，请检查平台接入层或会话上下文。", requires_ack=True,
                )
            )
        if request.attachment_ids or conversation.get("attachments"):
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
        has_attachment = bool(request.attachment_ids or conversation.get("attachments"))
        image_data_urls = _load_uploaded_images(request.attachment_ids)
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

        # The deterministic recommendation is available before any remote model call.
        # Emit it as a separate structured event so the operator can start reading and
        # acting while the customer-facing draft is still being generated.
        if on_partial:
            await on_partial(
                {
                    "recommended_action": _recommended_action(request, best, order_ids),
                    "action_steps": _action_steps(request, best, order_ids),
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
            if llm_config.enabled and llm_config.provider != "none":
                try:
                    system, user = decision_prompt(
                        request.message,
                        [
                            {"title": item.title, "kind": item.kind, "content": item.content,
                             "conditions": item.conditions, "constraints": item.constraints}
                            for item in generation_candidates
                        ],
                        conversation, request.reply_count, image_data_urls,
                    )
                    if on_stage:
                        await on_stage("开始生成客服可读草稿")
                    gateway = LLMGateway(self.store)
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
                    generation_status = "llm_grounded"
                    model_name = llm_config.model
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
        if not candidates:
            return DecisionResponse(
                decision="ask", reply_draft=reply_draft, reply_drafts=reply_drafts,
                recommended_action=_recommended_action(request, None, order_ids),
                action_steps=_action_steps(request, None, order_ids),
                reply_cautions=_reply_cautions([], order_ids, has_attachment, _topic(request.message, None), reply_draft),
                evidence_ids=[], missing_facts=missing_facts,
                risk_flags=["no_evidence"], operator_signals=signals,
                knowledge_snapshot="sqlite-local", context_revision=int(conversation.get("context_revision", 0)),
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
            recommended_action=_recommended_action(request, best, order_ids),
            action_steps=_action_steps(request, best, order_ids),
            reply_cautions=reply_cautions,
            evidence_ids=[unit.knowledge_id for unit in candidates],
            missing_facts=missing_facts,
            risk_flags=output_risks, operator_signals=signals,
            knowledge_snapshot="sqlite-local", context_revision=int(conversation.get("context_revision", 0)),
            model_name=model_name, generation_status=generation_status,
        )
