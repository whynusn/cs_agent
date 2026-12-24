"""Rolling history summary cached in the customer session payload."""

from __future__ import annotations

import asyncio
import logging
import os
from datetime import UTC, datetime
from typing import Any

from cs_agent.core.logging import log_event
from cs_agent.llm.gateway import LLMGateway
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)
_SUMMARY_KEY = "history_summary"
_DEFAULT_TRIGGER_MESSAGES = 16
_MAX_SUMMARY_CHARS = 800
_MAX_SOURCE_MESSAGES = 60
_MAX_SOURCE_CHARS = 260
_SUMMARY_TIMEOUT_S = 8.0

_SYSTEM_PROMPT = (
    "你是电商客服会话摘要助手。只依据给出的对话原文压缩更早的会话，不得编造事实、金额或承诺。"
    "请用中文输出不超过 800 字的结构化摘要，包含五项：客户诉求、商品与规格、已承诺金额或方案、"
    "时效与节点、未决问题；没有信息的项写“无”。不要输出标题以外的解释，也不要复述整段对话。"
)
_IN_FLIGHT: set[str] = set()


def _summary_threshold() -> int:
    raw = os.getenv("CS_AGENT_SUMMARY_TRIGGER_MESSAGES", str(_DEFAULT_TRIGGER_MESSAGES)).strip()
    try:
        return max(1, int(raw))
    except ValueError:
        return _DEFAULT_TRIGGER_MESSAGES


def get_history_summary(store: SQLiteStore, session_id: str) -> str | None:
    """Return the cached rolling summary for a session, if any."""

    payload = store.merge_session_payload(session_id, {})
    entry = payload.get(_SUMMARY_KEY)
    if not isinstance(entry, dict):
        return None
    text = entry.get("text")
    return text.strip()[:_MAX_SUMMARY_CHARS] if isinstance(text, str) and text.strip() else None


def _bounded(value: Any, limit: int) -> str:
    text = str(value or "").strip().replace("\n", " ")
    return text if len(text) <= limit else text[:limit] + "…"


def deterministic_summary(messages: list[dict[str, Any]]) -> str:
    """Rule-based fallback that preserves the five key fact categories."""

    customer_texts = [
        _bounded(item.get("text"), _MAX_SOURCE_CHARS)
        for item in messages
        if str(item.get("actor_type") or "") == "customer" and str(item.get("text") or "").strip()
    ]
    agent_texts = [
        _bounded(item.get("text"), _MAX_SOURCE_CHARS)
        for item in messages
        if str(item.get("actor_type") or "") != "customer" and str(item.get("text") or "").strip()
    ]
    spec_keywords = ("码", "尺寸", "颜色", "规格", "型号", "材质", "款式")
    promise_keywords = ("补", "退", "换", "元", "优惠券", "承担", "报销", "安排")
    time_keywords = ("今天", "明天", "后天", "小时", "天内", "发货", "到货", "时效", "之前")
    specs = [text for text in customer_texts if any(word in text for word in spec_keywords)]
    promises = [text for text in agent_texts if any(word in text for word in promise_keywords)]
    timelines = [text for text in (*agent_texts, *customer_texts) if any(word in text for word in time_keywords)]
    pending = [
        text
        for text in customer_texts
        if any(word in text for word in ("吗", "怎么", "什么时候", "能不能", "可以吗", "？", "?"))
    ]
    sections = [
        "客户诉求：" + (customer_texts[-1] if customer_texts else "无"),
        "商品与规格：" + (specs[-1] if specs else "无"),
        "已承诺金额或方案：" + (promises[-1] if promises else "无"),
        "时效与节点：" + (timelines[-1] if timelines else "无"),
        "未决问题：" + (pending[-1] if pending else "无"),
    ]
    return "\n".join(sections)[:_MAX_SUMMARY_CHARS]


def _pending_messages(
    messages: list[dict[str, Any]],
    entry: dict[str, Any] | None,
) -> list[dict[str, Any]]:
    if not isinstance(entry, dict):
        return messages
    summarized_event_id = str(entry.get("summarized_event_id") or "")
    if summarized_event_id:
        for index, item in enumerate(messages):
            if str(item.get("event_id") or "") == summarized_event_id:
                return messages[index + 1 :]
    summarized_count = entry.get("summarized_count")
    if isinstance(summarized_count, int) and summarized_count > 0:
        return messages[summarized_count:]
    return messages


async def maybe_update_history_summary(
    store: SQLiteStore,
    session_id: str,
    *,
    gateway: LLMGateway | None = None,
    force: bool = False,
) -> str | None:
    """Summarize unsummarized messages in the background once the rolling window is full.

    LLM failure falls back to a deterministic summary and never blocks the main
    decision draft. The cached watermark is only advanced after a summary is
    produced, so a transient failure is retried on the next decision.
    """

    payload = store.merge_session_payload(session_id, {})
    entry = payload.get(_SUMMARY_KEY)
    entry = entry if isinstance(entry, dict) else None
    cached = get_history_summary(store, session_id)
    if session_id in _IN_FLIGHT:
        return cached
    messages = store.list_session_messages(session_id)
    pending = _pending_messages(messages, entry)
    threshold = _summary_threshold()
    if not force and len(pending) <= threshold:
        return cached
    if not pending:
        return cached

    _IN_FLIGHT.add(session_id)
    try:
        source = "\n".join(
            f"[{str(item.get('actor_type') or 'system')}] {_bounded(item.get('text'), _MAX_SOURCE_CHARS)}"
            for item in pending[-_MAX_SOURCE_MESSAGES:]
            if str(item.get("text") or "").strip()
        )
        text: str | None = None
        if source:
            try:
                router = gateway or LLMGateway.for_store(store)
                text = await asyncio.wait_for(
                    router.complete_with_legacy_fallback(
                        system=_SYSTEM_PROMPT,
                        user=source,
                        capability="decision",
                        purpose="history_summary",
                    ),
                    timeout=_SUMMARY_TIMEOUT_S,
                )
                text = text.strip()[:_MAX_SUMMARY_CHARS] or None
            except Exception as exc:  # noqa: BLE001 - summary must never break the draft
                log_event(
                    LOGGER,
                    logging.INFO,
                    "decision.summary.llm_fallback",
                    session_id=session_id,
                    error_type=type(exc).__name__,
                )
        text = text or deterministic_summary(pending)
        previous_count = int(entry.get("summarized_count") or 0) if entry else 0
        store.merge_session_payload(
            session_id,
            {
                _SUMMARY_KEY: {
                    "text": text,
                    "summarized_event_id": str(pending[-1].get("event_id") or ""),
                    "summarized_count": previous_count + len(pending),
                    "updated_at": datetime.now(UTC).isoformat(),
                }
            },
        )
        return text
    finally:
        _IN_FLIGHT.discard(session_id)
