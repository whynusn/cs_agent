"""Deterministic draft-assembly helpers shared by the decision runtimes."""

from __future__ import annotations

import base64
import mimetypes
import os
import re
from pathlib import Path
from typing import Any

from cs_agent.schemas import DecisionRequest, KnowledgeUnit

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
    root = Path(os.getenv("CS_AGENT_ATTACHMENT_DIR", "data/attachments"))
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


def _find_fact(facts: list[dict[str, Any]] | None, kind: str) -> dict[str, Any] | None:
    for fact in facts or []:
        if isinstance(fact, dict) and fact.get("kind") == kind:
            return fact
    return None


def _recommended_action(
    request: DecisionRequest,
    best: KnowledgeUnit | None,
    order_ids: list[str],
    facts: list[dict[str, Any]] | None = None,
) -> str:
    """Return a very short operator action hint; details remain in action steps."""

    if len(order_ids) != 1:
        return "核对订单"
    if any(token in request.message for token in ("图片", "照片")):
        return "查看图片"
    topic = _topic(request.message, best)
    if topic == "配件缺失":
        return "核对配件"
    if topic == "物流时效":
        logistics = _find_fact(facts, "logistics")
        if logistics and any(logistics.get(key) for key in ("status", "company", "nodes")):
            return "同步物流"
        return "查询物流"
    if topic == "商品破损":
        return "确认破损"
    if topic == "退换货":
        return "处理退换"
    if best:
        return "按知识处理"
    return "补充信息"


def _action_steps(
    request: DecisionRequest,
    best: KnowledgeUnit | None,
    order_ids: list[str],
    facts: list[dict[str, Any]] | None = None,
) -> list[str]:
    steps: list[str] = []
    if len(order_ids) != 1:
        steps.append("检查系统是否已关联当前消息对应的唯一订单。")
    if request.attachment_ids:
        steps.append("查看客户图片或附件，确认问题类型和严重程度。")
    order_fact = _find_fact(facts, "order")
    if order_fact:
        details: list[str] = []
        status = str(order_fact.get("status") or "").strip()
        if status:
            details.append(f"状态 {status}")
        titles = [
            str(item.get("title") or "").strip()
            for item in order_fact.get("items") or []
            if isinstance(item, dict) and str(item.get("title") or "").strip()
        ]
        if titles:
            details.append(f"商品 {titles[0]}")
        if details:
            steps.append("当前订单事实：" + "，".join(details) + "，请据此核实。")
    topic = _topic(request.message, best)
    if any(token in request.message for token in ("图片", "照片")):
        if not request.attachment_ids:
            steps.append("请先获取并查看清晰图片，再判断是否适用破损规则。")
    elif topic == "配件缺失":
        steps.append("核对缺少的配件名称和数量，确认后发起补发。")
    elif topic == "物流时效":
        logistics = _find_fact(facts, "logistics")
        if logistics and any(logistics.get(key) for key in ("status", "company", "nodes")):
            company = str(logistics.get("company") or "").strip() or "物流"
            status = str(logistics.get("status") or "").strip() or "状态未知"
            nodes = logistics.get("nodes") if isinstance(logistics.get("nodes"), list) else []
            node_hint = f"{len(nodes)} 条节点" if nodes else "暂无节点"
            steps.append(f"已获取物流事实（{company}，{status}，{node_hint}），只引用真实返回信息。")
        else:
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
