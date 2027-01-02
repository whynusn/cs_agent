"""Whitelisted context assembly shared by the decision runtimes.

The LLM should receive the current customer turn, recent turns, facts that
belong to the current order, selected knowledge evidence, and explicit
risk/missing-fact checks.  Raw conversation snapshots contain internal IDs,
attachment URIs and stale fields that must not be copied into prompts.
"""

from __future__ import annotations

import json
import os
from typing import Any

from cs_agent.knowledge.retrieval import detect_topic
from cs_agent.schemas import DecisionHistoryItem, KnowledgeUnit

_FACT_KINDS = ("order", "logistics")
_MAX_HISTORY_ITEMS = 5000  # prompt-level safety bound; the 600-item compression threshold is upstream
_MAX_HISTORY_CHARS = 20000
_MAX_FACT_TEXT = 500
_MAX_FACT_ITEMS = 20
_MAX_ORDER_IDS = 10
_MAX_EVIDENCE_TEXT = 2000
_MAX_EVIDENCE_LIST_ITEMS = 10
_DEFAULT_CONTEXT_MAX_CHARS = 48000
_DEFAULT_RAW_HISTORY_MAX_CHARS = 32000
_DEFAULT_RAW_HISTORY_MAX_ITEMS = 600
_TERMINAL_ORDER_STATUSES = frozenset({
    "交易成功", "已完成", "已关闭", "交易关闭", "退款成功", "已退款", "退货退款成功",
    "成功", "关闭", "完成", "trade_success", "finished", "completed", "closed",
    "success", "refund_success", "refunded", "cancelled", "canceled",
})
_ORDER_INTENT_TOKENS = (
    "订单", "单号", "快递", "物流", "发货", "签收", "收货", "退款", "退货",
    "换货", "售后", "运单", "什么时候到", "没收到", "未收到", "催单",
    "补偿", "发票", "破损", "少发", "漏发", "错发",
)
_FACT_FIELDS = {
    "order": ("kind", "order_id", "status", "product_ids", "amount", "pay_time", "created_at", "items"),
    "logistics": ("kind", "order_id", "company", "status", "mail_no", "nodes"),
}


def facts_by_order(conversation: dict[str, Any]) -> dict[str, dict[str, Any]]:
    """Return facts keyed by order id, including legacy single-slot snapshots."""

    result: dict[str, dict[str, Any]] = {}
    raw = conversation.get("facts_by_order")
    if isinstance(raw, dict):
        for order_id, entry in raw.items():
            if not isinstance(order_id, str) or not order_id or not isinstance(entry, dict):
                continue
            facts = {
                kind: dict(fact)
                for kind, fact in entry.items()
                if kind in _FACT_KINDS and isinstance(fact, dict)
            }
            if facts:
                result[order_id] = facts
    legacy = conversation.get("facts")
    if isinstance(legacy, dict):
        for kind in _FACT_KINDS:
            fact = legacy.get(kind)
            if not isinstance(fact, dict):
                continue
            order_id = str(fact.get("order_id") or "").strip()
            if order_id:
                result.setdefault(order_id, {}).setdefault(kind, dict(fact))
    return result


def _bounded_text(value: Any, limit: int) -> str:
    if not isinstance(value, str):
        return ""
    text = value.strip()
    return text if len(text) <= limit else text[:limit] + "…"


def _bounded_string_list(value: Any, *, items: int, chars: int) -> list[str]:
    if not isinstance(value, list):
        return []
    result: list[str] = []
    for raw in value[:items]:
        if isinstance(raw, str) and raw.strip():
            result.append(_bounded_text(raw, chars))
        elif isinstance(raw, int) and not isinstance(raw, bool):
            result.append(str(raw))
    return result


def _bounded_fact(fact: dict[str, Any], kind: str) -> dict[str, Any]:
    """Keep only the fact fields needed by the prompt and bound their size."""

    bounded: dict[str, Any] = {}
    for key in _FACT_FIELDS[kind]:
        if key not in fact:
            continue
        value = fact[key]
        if key in {"kind", "order_id", "status", "company", "mail_no", "pay_time", "created_at"}:
            bounded[key] = _bounded_text(value, _MAX_FACT_TEXT)
        elif key == "product_ids":
            bounded[key] = _bounded_string_list(value, items=_MAX_FACT_ITEMS, chars=200)
        elif key == "amount":
            if isinstance(value, (int, float)) and not isinstance(value, bool):
                bounded[key] = value
        elif key == "items":
            items: list[dict[str, Any]] = []
            if isinstance(value, list):
                for raw in value[:_MAX_FACT_ITEMS]:
                    if not isinstance(raw, dict):
                        continue
                    entry: dict[str, Any] = {}
                    if "product_id" in raw:
                        entry["product_id"] = _bounded_text(raw.get("product_id"), 200)
                    if "title" in raw:
                        entry["title"] = _bounded_text(raw.get("title"), _MAX_FACT_TEXT)
                    if isinstance(raw.get("price"), (int, float)) and not isinstance(raw.get("price"), bool):
                        entry["price"] = raw["price"]
                    if isinstance(raw.get("quantity"), int) and not isinstance(raw.get("quantity"), bool):
                        entry["quantity"] = raw["quantity"]
                    if entry:
                        items.append(entry)
            bounded[key] = items
        elif key == "nodes":
            nodes: list[dict[str, str]] = []
            if isinstance(value, list):
                for raw in value[:_MAX_FACT_ITEMS]:
                    if not isinstance(raw, dict):
                        continue
                    entry = {}
                    if "time" in raw:
                        entry["time"] = _bounded_text(raw.get("time"), 200)
                    if "description" in raw:
                        entry["description"] = _bounded_text(raw.get("description"), _MAX_FACT_TEXT)
                    if entry:
                        nodes.append(entry)
            bounded[key] = nodes
    return bounded


def selected_facts(conversation: dict[str, Any], order_ids: list[str]) -> list[dict[str, Any]]:
    """Return facts relevant to the requested orders with observation metadata."""

    indexed = facts_by_order(conversation)
    timestamps = conversation.get("fact_timestamps")
    timestamps = timestamps if isinstance(timestamps, dict) else {}
    # An explicit empty list means "no relevant order", not "all historical orders".
    relevant_order_ids = [order_id for order_id in order_ids if order_id in indexed]
    selected: list[dict[str, Any]] = []
    for order_id in relevant_order_ids[:_MAX_ORDER_IDS]:
        for kind in _FACT_KINDS:
            fact = indexed[order_id].get(kind)
            if not isinstance(fact, dict):
                continue
            item = _bounded_fact(fact, kind)
            observed_at = timestamps.get(f"{kind}:{order_id}") or timestamps.get(kind)
            if isinstance(observed_at, str) and observed_at:
                item["observed_at"] = _bounded_text(observed_at, 100)
            selected.append(item)
    return selected


def fact_consistency_issues(conversation: dict[str, Any], order_ids: list[str]) -> list[str]:
    """Report missing or unconfirmed facts without inventing new requirements."""

    issues: list[str] = []
    indexed = facts_by_order(conversation)
    if len(order_ids) == 1 and indexed and order_ids[0] not in indexed:
        issues.append("当前订单事实缺失")
    association_status = conversation.get("association_status")
    if len(order_ids) == 1 and association_status == "missing":
        issues.append("订单关联未确认")
    return issues


def has_order_intent(message: str) -> bool:
    """Whether the customer turn asks about an order, shipment, or after-sales."""

    text = str(message or "")
    return any(token in text for token in _ORDER_INTENT_TOKENS)


def resolve_relevant_order_ids(
    conversation: dict[str, Any],
    message: str,
) -> list[str]:
    """Narrow a multi-order conversation down to at most one relevant order.

    An order number explicitly named in the current message wins. Otherwise
    prefer the newest unfinished order, falling back to the most recently
    updated order. Returning ``[]`` is meaningful: it means no order was
    confidently linked, so no historical order facts should be injected.
    """

    if not isinstance(conversation, dict):
        return []
    raw_ids = conversation.get("order_ids")
    candidates = [str(item).strip() for item in raw_ids if str(item).strip()] if isinstance(raw_ids, list) else []
    candidates.extend(order_id for order_id in facts_by_order(conversation) if order_id and order_id != "_")
    candidates = list(dict.fromkeys(candidates))
    if not candidates:
        return []
    if len(candidates) == 1:
        return [candidates[0]]

    text = str(message or "")
    mentions = [
        (text.find(order_id), order_id)
        for order_id in sorted(candidates, key=len, reverse=True)
        if order_id and order_id in text
    ]
    if mentions:
        mentions.sort(key=lambda item: item[0])
        return [mentions[-1][1]]

    indexed = facts_by_order(conversation)
    timestamps = conversation.get("fact_timestamps")
    timestamps = timestamps if isinstance(timestamps, dict) else {}

    def _rank(order_id: str) -> tuple[int, str, str]:
        order_fact = indexed.get(order_id, {}).get("order")
        status = str((order_fact or {}).get("status") or "").strip().lower()
        unfinished = 0 if status in _TERMINAL_ORDER_STATUSES else 1
        latest = max(
            (
                str(timestamps.get(f"{kind}:{order_id}") or "")
                for kind in _FACT_KINDS
            ),
            default="",
        )
        return (unfinished, latest, order_id)

    return [max(candidates, key=_rank)]


def session_context(
    conversation: dict[str, Any],
    *,
    order_ids: list[str],
    product_ids: list[str],
) -> dict[str, Any]:
    """Build the only conversation snapshot that may be sent to a model."""

    association_status = conversation.get("association_status")
    if not isinstance(association_status, str) or not association_status:
        association_status = "confirmed" if len(order_ids) == 1 else "ambiguous" if order_ids else "missing"
    context = {
        "order_ids": list(dict.fromkeys(order_ids)),
        "product_ids": list(dict.fromkeys(product_ids)),
        "association_status": association_status,
        "facts": selected_facts(conversation, order_ids),
    }
    profile = _safe_customer_profile(conversation.get("customer_profile"))
    if profile:
        context["customer_profile"] = profile
    return context


def _safe_customer_profile(value: Any) -> dict[str, Any]:
    """Whitelist profile fields before they reach the model."""

    if not isinstance(value, dict):
        return {}
    profile: dict[str, Any] = {}
    for key in ("buyer_nick", "nickname", "sns_nick", "display_name", "member_level", "level"):
        item = value.get(key)
        if isinstance(item, str) and item.strip():
            profile[key] = item.strip()[:100]
    for key in ("order_count", "total_orders"):
        item = value.get(key)
        if isinstance(item, int) and not isinstance(item, bool) and 0 <= item <= 1_000_000:
            profile[key] = item
    tags = value.get("tags")
    if isinstance(tags, list):
        cleaned = [str(item).strip()[:50] for item in tags if isinstance(item, str) and item.strip()]
        if cleaned:
            profile["tags"] = cleaned[:10]
    return profile


def knowledge_evidence(units: list[KnowledgeUnit]) -> list[dict[str, Any]]:
    """Project selected knowledge with the fields needed to apply it safely."""

    evidence: list[dict[str, Any]] = []
    for unit in units:
        evidence.append(
            {
                "knowledge_id": _bounded_text(unit.knowledge_id, 200),
                "version": unit.version,
                "title": _bounded_text(unit.title, 300),
                "kind": unit.kind,
                "trigger": _bounded_text(unit.trigger, 500),
                "content": _bounded_text(unit.content, _MAX_EVIDENCE_TEXT),
                "conditions": _bounded_string_list(
                    unit.conditions, items=_MAX_EVIDENCE_LIST_ITEMS, chars=_MAX_FACT_TEXT
                ),
                "constraints": _bounded_string_list(
                    unit.constraints, items=_MAX_EVIDENCE_LIST_ITEMS, chars=_MAX_FACT_TEXT
                ),
                "notes": _bounded_text(unit.notes, 1000),
                "variables": _bounded_string_list(
                    unit.variables, items=_MAX_EVIDENCE_LIST_ITEMS, chars=200
                ),
                "risk_flags": _bounded_string_list(
                    unit.risk_flags, items=_MAX_EVIDENCE_LIST_ITEMS, chars=200
                ),
                "application_mode": unit.application_mode,
                "template_mode": unit.template_mode,
                "intent": unit.intent,
            }
        )
        if unit.params.get("slot_map"):
            evidence[-1]["slot_map"] = [
                {
                    "token": str(slot.get("token", ""))[:20],
                    "occurrence": slot.get("occurrence", 1),
                    "meaning": str(slot.get("meaning", ""))[:120],
                }
                for slot in unit.params["slot_map"][:6]
                if isinstance(slot, dict)
            ]
    return evidence


def sanitize_history(history: list[dict[str, Any]] | None) -> list[dict[str, Any]]:
    """Keep only fields that help the model understand prior turns."""

    sanitized: list[dict[str, Any]] = []
    for item in (history or [])[-_MAX_HISTORY_ITEMS:]:
        if isinstance(item, DecisionHistoryItem):
            data = item.model_dump()
        elif isinstance(item, dict):
            data = item
        else:
            continue
        entry = {
            key: data[key]
            for key in ("message_id", "actor_type", "occurred_at")
            if data.get(key) not in (None, "")
        }
        entry["text"] = _bounded_text(data.get("text"), _MAX_HISTORY_CHARS)
        attachment_count = data.get("attachment_count")
        if isinstance(attachment_count, int) and attachment_count > 0:
            entry["attachment_count"] = attachment_count
        sanitized.append(entry)
    return sanitized


def context_budget_chars() -> int:
    """Read the prompt character budget; zero or invalid values disable trimming."""

    raw = os.getenv("CS_AGENT_CONTEXT_MAX_CHARS", str(_DEFAULT_CONTEXT_MAX_CHARS)).strip()
    try:
        value = int(raw)
    except ValueError:
        return _DEFAULT_CONTEXT_MAX_CHARS
    return max(0, value)


def raw_history_max_chars() -> int:
    """Maximum raw-history characters injected without any compression."""

    raw = os.getenv("CS_AGENT_RAW_HISTORY_MAX_CHARS", str(_DEFAULT_RAW_HISTORY_MAX_CHARS)).strip()
    try:
        value = int(raw)
    except ValueError:
        return _DEFAULT_RAW_HISTORY_MAX_CHARS
    return max(1, value)


def raw_history_max_items() -> int:
    """Maximum raw-history message count before older turns are compressed."""

    raw = os.getenv("CS_AGENT_RAW_HISTORY_MAX_ITEMS", str(_DEFAULT_RAW_HISTORY_MAX_ITEMS)).strip()
    try:
        value = int(raw)
    except ValueError:
        return _DEFAULT_RAW_HISTORY_MAX_ITEMS
    return max(1, value)


def _json_size(value: Any) -> int:
    return len(json.dumps(value, ensure_ascii=False))


def fit_prompt_context(context: dict[str, Any], max_chars: int) -> dict[str, Any]:
    """Trim the lowest-value prompt sections until the JSON context fits a budget."""

    if max_chars <= 0 or _json_size(context) <= max_chars:
        return context
    history = context.get("近期对话")
    if isinstance(history, list):
        history = list(history)
        context["近期对话"] = history
        while history and _json_size(context) > max_chars:
            history.pop(0)
    tool_results = context.get("工具结果")
    if isinstance(tool_results, list):
        tool_results = list(tool_results)
        context["工具结果"] = tool_results
        while tool_results and _json_size(context) > max_chars:
            tool_results.pop()
    evidence = context.get("知识证据")
    if isinstance(evidence, list):
        evidence = list(evidence)
        context["知识证据"] = evidence
        while len(evidence) > 1 and _json_size(context) > max_chars:
            evidence.pop()
    session = context.get("会话事实")
    facts = session.get("facts") if isinstance(session, dict) else None
    if isinstance(facts, list):
        facts = list(facts)
        session["facts"] = facts
        while len(facts) > 1 and _json_size(context) > max_chars:
            facts.pop()
    if _json_size(context) > max_chars and isinstance(evidence, list):
        for index, raw_item in enumerate(evidence):
            if not isinstance(raw_item, dict):
                continue
            item = dict(raw_item)
            evidence[index] = item
            for key in ("content", "notes", "trigger", "title"):
                value = item.get(key)
                if not isinstance(value, str) or not value:
                    continue
                text = value
                while text and _json_size(context) > max_chars:
                    overflow = _json_size(context) - max_chars
                    cut = max(1, min(len(text), overflow))
                    text = text[:-cut]
                    item[key] = f"{text}…" if text else ""
                if _json_size(context) <= max_chars:
                    break
            if _json_size(context) <= max_chars:
                break
            for key in ("conditions", "constraints", "variables", "risk_flags"):
                value = item.get(key)
                if isinstance(value, list) and len(value) > 1 and _json_size(context) > max_chars:
                    item[key] = value[:1]
            if _json_size(context) <= max_chars:
                break
    message = context.get("客户消息")
    if isinstance(message, str) and message and _json_size(context) > max_chars:
        text = message
        while text and _json_size(context) > max_chars:
            overflow = _json_size(context) - max_chars
            cut = max(1, min(len(text), overflow))
            text = text[:-cut]
            context["客户消息"] = f"{text}…" if text else ""
    return context


def _needs_history_context(message: str) -> bool:
    """Include recent customer turns for short or referential follow-ups."""

    text = (message or "").strip()
    if not text or detect_topic(text) is None:
        return True
    if len(text) <= 12:
        return True
    return any(cue in text for cue in ("那", "这个", "那个", "它", "上次", "还是", "呢"))


def retrieval_query(
    message: str,
    history: list[DecisionHistoryItem] | None,
    facts: list[dict[str, Any]],
) -> str:
    """Expand the current turn with recent customer intent and product titles."""

    parts: list[str] = [message.strip()] if message.strip() else []
    customer_texts: list[str] = []
    for item in history or []:
        if isinstance(item, DecisionHistoryItem):
            actor_type = item.actor_type
            text = item.text.strip()
        elif isinstance(item, dict):
            actor_type = str(item.get("actor_type") or "")
            text = str(item.get("text") or "").strip()
        else:
            continue
        if actor_type == "customer" and text:
            customer_texts.append(text)
    if _needs_history_context(message):
        for text in customer_texts[-3:]:
            if text not in parts:
                parts.append(text)
    titles: list[str] = []
    for fact in facts:
        if fact.get("kind") != "order":
            continue
        for item in fact.get("items") or []:
            if not isinstance(item, dict):
                continue
            title = str(item.get("title") or "").strip()
            if title and title not in titles:
                titles.append(title)
    parts.extend(titles[:5])
    return " ".join(part for part in parts if part)
