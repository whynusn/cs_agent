"""Whitelisted context assembly shared by the decision runtimes.

The LLM should receive the current customer turn, recent turns, facts that
belong to the current order, selected knowledge evidence, and explicit
risk/missing-fact checks.  Raw conversation snapshots contain internal IDs,
attachment URIs and stale fields that must not be copied into prompts.
"""

from __future__ import annotations

from typing import Any

from cs_agent.knowledge.retrieval import detect_topic
from cs_agent.schemas import DecisionHistoryItem, KnowledgeUnit

_FACT_KINDS = ("order", "logistics")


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


def selected_facts(conversation: dict[str, Any], order_ids: list[str]) -> list[dict[str, Any]]:
    """Return facts relevant to the requested orders with observation metadata."""

    indexed = facts_by_order(conversation)
    timestamps = conversation.get("fact_timestamps")
    timestamps = timestamps if isinstance(timestamps, dict) else {}
    relevant_order_ids = (
        [order_id for order_id in order_ids if order_id in indexed] if order_ids else list(indexed)
    )
    selected: list[dict[str, Any]] = []
    for order_id in relevant_order_ids:
        for kind in _FACT_KINDS:
            fact = indexed[order_id].get(kind)
            if not isinstance(fact, dict):
                continue
            item = dict(fact)
            observed_at = timestamps.get(f"{kind}:{order_id}") or timestamps.get(kind)
            if isinstance(observed_at, str) and observed_at:
                item["observed_at"] = observed_at
            selected.append(item)
    return selected


def fact_consistency_issues(conversation: dict[str, Any], order_ids: list[str]) -> list[str]:
    """Report missing or unconfirmed facts without inventing new requirements."""

    issues: list[str] = []
    indexed = facts_by_order(conversation)
    if len(order_ids) == 1 and indexed and order_ids[0] not in indexed:
        issues.append("当前订单事实缺失")
    association_status = conversation.get("association_status")
    if (
        len(order_ids) == 1
        and isinstance(association_status, str)
        and association_status
        and association_status != "confirmed"
    ):
        issues.append("订单关联未确认")
    return issues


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

    return [
        {
            "knowledge_id": unit.knowledge_id,
            "version": unit.version,
            "title": unit.title,
            "kind": unit.kind,
            "trigger": unit.trigger,
            "content": unit.content,
            "conditions": unit.conditions,
            "constraints": unit.constraints,
            "notes": unit.notes,
            "variables": unit.variables,
            "risk_flags": unit.risk_flags,
        }
        for unit in units
    ]


def sanitize_history(history: list[dict[str, Any]] | None) -> list[dict[str, Any]]:
    """Keep only fields that help the model understand prior turns."""

    sanitized: list[dict[str, Any]] = []
    for item in history or []:
        if isinstance(item, DecisionHistoryItem):
            data = item.model_dump()
        elif isinstance(item, dict):
            data = item
        else:
            continue
        entry = {
            key: data[key]
            for key in ("message_id", "actor_type", "occurred_at", "text")
            if data.get(key) not in (None, "")
        }
        attachment_count = data.get("attachment_count")
        if isinstance(attachment_count, int) and attachment_count > 0:
            entry["attachment_count"] = attachment_count
        sanitized.append(entry)
    return sanitized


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
    if detect_topic(message) is None:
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
