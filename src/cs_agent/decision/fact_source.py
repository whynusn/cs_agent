"""Fact-source descriptors and freshness checks for session snapshots."""

from __future__ import annotations

import os
from datetime import UTC, datetime
from typing import Any

_DEFAULT_FACT_TTL_SECONDS = 600


def fact_ttl_seconds() -> int:
    """Maximum accepted age of an order/logistics snapshot before warning."""

    raw = os.getenv("CS_AGENT_FACT_TTL_SECONDS", str(_DEFAULT_FACT_TTL_SECONDS)).strip()
    try:
        return max(1, int(raw))
    except ValueError:
        return _DEFAULT_FACT_TTL_SECONDS


def _parse_timestamp(value: Any) -> datetime | None:
    if not isinstance(value, str) or not value.strip():
        return None
    text = value.strip().replace("Z", "+00:00")
    try:
        parsed = datetime.fromisoformat(text)
    except ValueError:
        return None
    return parsed if parsed.tzinfo else parsed.replace(tzinfo=UTC)


def describe_fact_sources(
    conversation: dict[str, Any],
    *,
    now: datetime | None = None,
    ttl_seconds: int | None = None,
) -> list[dict[str, Any]]:
    """Annotate every order/logistics fact with its source and staleness."""

    current = now or datetime.now(UTC)
    ttl = ttl_seconds if ttl_seconds is not None else fact_ttl_seconds()
    indexed = conversation.get("facts_by_order")
    candidates: list[tuple[str, dict[str, Any]]] = []
    if isinstance(indexed, dict):
        for order_id, entry in indexed.items():
            if isinstance(entry, dict):
                for kind, fact in entry.items():
                    if kind in {"order", "logistics"} and isinstance(fact, dict):
                        candidates.append((str(order_id), {"kind": kind, **fact}))
    legacy = conversation.get("facts")
    if isinstance(legacy, dict):
        for kind in ("order", "logistics"):
            fact = legacy.get(kind)
            if isinstance(fact, dict):
                candidates.append((str(fact.get("order_id") or ""), {"kind": kind, **fact}))

    described: list[dict[str, Any]] = []
    seen: set[tuple[str, str, str]] = set()
    for order_id, fact in candidates:
        observed_at = str(fact.get("observed_at") or fact.get("updated_at") or "")
        parsed = _parse_timestamp(observed_at)
        age_seconds = max(0, int((current - parsed).total_seconds())) if parsed else None
        stale = age_seconds is None or age_seconds > ttl
        source = str(fact.get("source") or "session_snapshot")
        key = (str(fact.get("kind") or ""), order_id, observed_at)
        if key in seen:
            continue
        seen.add(key)
        described.append({
            "kind": str(fact.get("kind") or ""),
            "order_id": order_id,
            "source": source,
            "observed_at": observed_at or None,
            "age_seconds": age_seconds,
            "ttl_seconds": ttl,
            "stale": stale,
        })
    return described


def fact_freshness_cautions(conversation: dict[str, Any], *, now: datetime | None = None) -> list[str]:
    """Return operator-facing cautions when a snapshot has no timestamp or is old."""

    cautions: list[str] = []
    for entry in describe_fact_sources(conversation, now=now):
        if not entry["stale"]:
            continue
        label = "订单" if entry["kind"] == "order" else "物流"
        order_hint = f"（{entry['order_id']}）" if entry["order_id"] else ""
        if entry["observed_at"] is None:
            cautions.append(
                f"{label}快照{order_hint}缺少采集时间，不能当作平台实时状态，发送前请核实。"
            )
        else:
            cautions.append(
                f"{label}快照{order_hint}已超过 {entry['ttl_seconds']} 秒，可能过期，发送前请核实平台最新状态。"
            )
        if len(cautions) >= 3:
            break
    return cautions
