"""Overflow-only rolling history summary cached in the customer session payload.

The raw conversation window is intentionally generous: within the configured
character (32,000) and message-count (600) thresholds the original messages are
injected as-is with no compression. Only turns pushed out of that window are
compressed into a bounded rolling summary, and the watermark is a single
``event_id`` so long histories never lose track of their position.

Invariants:
- reading the summary never opens a write transaction;
- each batch summarizes the OLDEST unsummarized overflow messages and advances
  the watermark only to the last message actually summarized in that batch;
- when the combined summary exceeds the cap, it is re-compressed by the LLM, or
  (on fallback) trimmed at the OLD end so the newest commitments are never cut;
- the current turn can also include a deterministic summary of unsummarized
  overflow immediately (no one-turn lag before background compression finishes).
"""

from __future__ import annotations

import asyncio
import logging
import os
from datetime import UTC, datetime
from typing import Any

from cs_agent.core.logging import log_event
from cs_agent.decision.context import raw_history_max_chars, raw_history_max_items
from cs_agent.llm.gateway import LLMGateway
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)
_SUMMARY_KEY = "history_summary"
_MAX_SUMMARY_CHARS = 2000
_MAX_INCREMENT_CHARS = 800
_MAX_SOURCE_MESSAGES = 80
_MAX_SOURCE_CHARS = 260
_SUMMARY_TIMEOUT_S = 8.0
_MAX_WATERMARK_ROWS = 5000

_SYSTEM_PROMPT = (
    "你是电商客服会话摘要助手。只依据给出的对话原文压缩被挤出原文窗口的更早会话，"
    "不得编造事实、金额或承诺。请用中文输出不超过 800 字的结构化摘要，包含五项："
    "客户诉求、商品与规格、已承诺金额或方案、时效与节点、未决问题；没有信息的项写“无”。"
    "不要输出标题以外的解释，也不要复述整段对话。"
)
_RECOMPRESS_PROMPT = (
    "你是电商客服会话摘要压缩助手。请把给定的旧摘要与新增摘要合并压缩为不超过 1200 字的"
    "中文结构化摘要，必须保留五项（客户诉求、商品与规格、已承诺金额或方案、时效与节点、未决问题），"
    "已承诺的金额、订单号、规格与时间优先级最高，绝不丢失或编造。只输出合并后的摘要正文。"
)
_IN_FLIGHT: set[str] = set()


def _summary_trigger_chars() -> int:
    """Raw character window above which older turns start being summarized."""

    raw = os.getenv("CS_AGENT_SUMMARY_TRIGGER_CHARS", "").strip()
    if raw:
        try:
            return max(1, int(raw))
        except ValueError:
            pass
    return raw_history_max_chars()


def _summary_trigger_items() -> int:
    """Raw message-count threshold above which older turns are summarized."""

    raw = os.getenv("CS_AGENT_SUMMARY_TRIGGER_ITEMS", "").strip()
    if raw:
        try:
            return max(1, int(raw))
        except ValueError:
            pass
    return raw_history_max_items()


def _summary_entry(store: SQLiteStore, session_id: str) -> dict[str, Any] | None:
    entry = store.get_session_payload(session_id).get(_SUMMARY_KEY)
    return entry if isinstance(entry, dict) else None


def get_history_summary(store: SQLiteStore, session_id: str) -> str | None:
    """Return the cached rolling summary for a session (pure SELECT)."""

    entry = _summary_entry(store, session_id)
    if entry is None:
        return None
    text = entry.get("text")
    return text.strip()[:_MAX_SUMMARY_CHARS] if isinstance(text, str) and text.strip() else None


def _bounded(value: Any, limit: int) -> str:
    text = str(value or "").strip().replace("\n", " ")
    return text if len(text) <= limit else text[:limit] + "…"


def _message_chars(item: dict[str, Any]) -> int:
    return len(str(item.get("text") or "")) + len(item.get("attachments_json") or "[]")


def deterministic_summary(messages: list[dict[str, Any]]) -> str:
    """Rule-based fallback that preserves the five key fact categories."""

    # Keep latest demands/promises from the tail while sampling the oldest
    # customer intent at the start so long overflow batches stay representative.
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
    return "\n".join(sections)[:_MAX_INCREMENT_CHARS]


def split_raw_window(
    messages: list[dict[str, Any]],
    max_chars: int,
    max_items: int,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Split ``messages`` into ``(overflow_prefix, raw_tail)`` with no gaps/overlaps.

    The raw tail fits within both ``max_chars`` and ``max_items`` (and always keeps
    at least the newest message). Every message outside that tail belongs to the
    overflow prefix.
    """

    if not messages:
        return [], []
    kept_chars = 0
    keep_from = len(messages) - 1
    for index in range(len(messages) - 1, -1, -1):
        size = _message_chars(messages[index])
        count_kept = len(messages) - index
        if count_kept > max_items:
            break
        if kept_chars + size > max_chars and index < len(messages) - 1:
            break
        kept_chars += size
        keep_from = index
    return messages[:keep_from], messages[keep_from:]


def _overflow_messages(
    messages: list[dict[str, Any]],
    raw_window_chars: int,
    raw_window_items: int,
) -> list[dict[str, Any]]:
    """Return the prefix that exceeds either the character or item window."""

    return split_raw_window(messages, raw_window_chars, raw_window_items)[0]


def _pending_messages(
    store: SQLiteStore,
    session_id: str,
    entry: dict[str, Any] | None,
) -> list[dict[str, Any]]:
    """Read every message after the summary watermark, without a 100-row cap."""

    watermark = str(entry.get("summarized_event_id") or "") if isinstance(entry, dict) else ""
    return store.list_session_messages_after_event(
        session_id, watermark or None, limit=_MAX_WATERMARK_ROWS
    )


def _keep_newest_summary(combined: str, limit: int = _MAX_SUMMARY_CHARS) -> str:
    """Trim an oversized fallback at the OLD end, keeping the newest increment intact."""

    if len(combined) <= limit:
        return combined
    # Prefer keeping the latest [新增] block and as much recent older context as fits.
    marker = "[新增]"
    marker_pos = combined.rfind(marker)
    if marker_pos > 0:
        tail = combined[marker_pos:]
        if len(tail) <= limit:
            budget = limit - len(tail) - 2
            head = combined[:marker_pos].strip()[-max(0, budget):]
            return (head + "\n\n" + tail).strip()[:limit]
    return combined[-limit:].lstrip("…")


async def _call_summary_llm(
    router: LLMGateway,
    *,
    system: str,
    source: str,
    session_id: str,
    event_name: str,
    max_chars: int,
) -> str | None:
    try:
        text = await asyncio.wait_for(
            router.complete_with_legacy_fallback(
                system=system,
                user=source,
                capability="decision",
                purpose="history_summary",
            ),
            timeout=_SUMMARY_TIMEOUT_S,
        )
        cleaned = (text or "").strip()
        if not cleaned:
            return None
        if len(cleaned) > max_chars:
            cleaned = _keep_newest_summary(cleaned, max_chars)
        return cleaned
    except Exception as exc:  # noqa: BLE001 - summary must never break the draft
        log_event(
            LOGGER,
            logging.INFO,
            event_name,
            session_id=session_id,
            error_type=type(exc).__name__,
        )
        return None


def build_turn_history_summary(store: SQLiteStore, session_id: str) -> str | None:
    """Combine cached summary with immediate deterministic summary of pending overflow.

    Eliminates the one-turn lag where messages already pushed out of the raw window
    would be absent from both raw context and summary until background LLM finishes.
    """

    cached = get_history_summary(store, session_id)
    entry = _summary_entry(store, session_id)
    pending = _pending_messages(store, session_id, entry)
    if not pending:
        return cached
    overflow = _overflow_messages(pending, _summary_trigger_chars(), _summary_trigger_items())
    if not overflow:
        return cached
    instant = deterministic_summary(overflow)
    combined = f"{cached}\n\n[即时溢出]\n{instant}" if cached else instant
    return _keep_newest_summary(combined)


async def maybe_update_history_summary(
    store: SQLiteStore,
    session_id: str,
    *,
    gateway: LLMGateway | None = None,
    force: bool = False,
) -> str | None:
    """Compress only messages pushed out of the raw window, oldest batch first."""

    entry = _summary_entry(store, session_id)
    cached = get_history_summary(store, session_id)
    if session_id in _IN_FLIGHT:
        return cached
    pending = _pending_messages(store, session_id, entry)
    if not pending:
        return cached
    window_chars = _summary_trigger_chars()
    window_items = _summary_trigger_items()
    to_summarize = _overflow_messages(pending, window_chars, window_items)
    if force and not to_summarize:
        to_summarize = pending
    if not to_summarize:
        return cached

    # Only summarize the oldest batch and advance the watermark to batch[-1].
    batch = to_summarize[:_MAX_SOURCE_MESSAGES]
    _IN_FLIGHT.add(session_id)
    try:
        source = "\n".join(
            f"[{str(item.get('actor_type') or 'system')}] {_bounded(item.get('text'), _MAX_SOURCE_CHARS)}"
            for item in batch
            if str(item.get("text") or "").strip()
        )
        text: str | None = None
        router: LLMGateway | None = None
        if source:
            router = gateway or LLMGateway.for_store(store)
            text = await _call_summary_llm(
                router,
                system=_SYSTEM_PROMPT,
                source=source,
                session_id=session_id,
                event_name="decision.summary.llm_fallback",
                max_chars=_MAX_INCREMENT_CHARS,
            )
        increment = text or deterministic_summary(batch)
        combined = f"{cached}\n\n[新增]\n{increment}" if cached else increment
        if len(combined) > _MAX_SUMMARY_CHARS and cached:
            recompressed: str | None = None
            if router is None:
                try:
                    router = gateway or LLMGateway.for_store(store)
                except Exception:  # noqa: BLE001
                    router = None
            if router is not None:
                recompressed = await _call_summary_llm(
                    router,
                    system=_RECOMPRESS_PROMPT,
                    source=combined[:_MAX_SUMMARY_CHARS * 2],
                    session_id=session_id,
                    event_name="decision.summary.recompress_fallback",
                    max_chars=_MAX_SUMMARY_CHARS,
                )
            combined = recompressed if recompressed and len(recompressed) <= _MAX_SUMMARY_CHARS else _keep_newest_summary(combined)

        previous_count = int(entry.get("summarized_count") or 0) if entry else 0
        store.merge_session_payload(
            session_id,
            {
                _SUMMARY_KEY: {
                    "text": combined,
                    "summarized_event_id": str(batch[-1].get("event_id") or ""),
                    "summarized_count": previous_count + len(batch),
                    "trigger_chars": window_chars,
                    "trigger_items": window_items,
                    "updated_at": datetime.now(UTC).isoformat(),
                }
            },
        )
        return combined
    finally:
        _IN_FLIGHT.discard(session_id)
