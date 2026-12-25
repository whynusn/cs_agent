"""Per-session decision batching with quiet windows and stale-revision guards."""

from __future__ import annotations

import asyncio
import logging
import os
import time
from dataclasses import dataclass
from typing import Any

from cs_agent.core.logging import log_event
from cs_agent.decision.context import (
    raw_history_max_chars,
    raw_history_max_items,
    resolve_relevant_order_ids,
)
from cs_agent.decision.drafting import _MAX_ATTACHMENT_IMAGES
from cs_agent.decision.hybrid import DecisionRuntime, create_decision_service
from cs_agent.decision.summary import build_turn_history_summary, maybe_update_history_summary
from cs_agent.llm.gateway import LLMGateway
from cs_agent.overlay.hub import OverlayHub
from cs_agent.overlay.pushes import create_and_publish_push
from cs_agent.schemas import (
    Attachment,
    DecisionHistoryItem,
    DecisionRequest,
    DecisionResponse,
    OperatorSignal,
)
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)


def _auto_reply_count() -> int:
    raw = os.getenv("CS_AGENT_AUTO_REPLY_COUNT", "").strip()
    if raw:
        try:
            return max(1, min(4, int(raw)))
        except ValueError:
            pass
    return 2


@dataclass(slots=True)
class PendingDecision:
    """One scheduled decision attempt for a session revision."""

    session_id: str
    revision: int
    first_enqueued_at: float
    task: asyncio.Task[None]


class DecisionScheduler:
    """Merge bursts of platform events before invoking decision generation."""

    def __init__(
        self,
        store: SQLiteStore,
        *,
        decision_service: DecisionRuntime | None = None,
        hub: OverlayHub | None = None,
        quiet_window_ms: int = 1200,
        max_wait_ms: int = 4000,
        max_concurrent_sessions: int = 4,
        decision_timeout_ms: int = 20000,
        policy_version: str = "v1",
    ) -> None:
        self.store = store
        self.decision_service = decision_service or create_decision_service(store)
        self.hub = hub
        self.quiet_window_ms = quiet_window_ms
        self.max_wait_ms = max_wait_ms
        self.max_concurrent_sessions = max_concurrent_sessions
        self.decision_timeout_ms = decision_timeout_ms
        self.policy_version = policy_version
        self._pending: dict[str, PendingDecision] = {}
        self._active = 0
        self._slot_condition = asyncio.Condition()
        self._focus_waiting: set[str] = set()
        self._focused_session_key: str | None = None
        self._summary_tasks: dict[str, asyncio.Task[str | None]] = {}
        self.llm_gateway = LLMGateway.for_store(store)

    def _is_focused(self, session_key: str | None) -> bool:
        return bool(session_key and self._focused_session_key == session_key)

    async def set_focused_session(self, session_key: str | None) -> None:
        """Prioritize the conversation currently visible in the native overlay."""

        self._focused_session_key = session_key or None
        async with self._slot_condition:
            self._slot_condition.notify_all()

    async def _acquire_slot(self, session_key: str | None) -> None:
        """Reserve a decision slot; focused sessions jump ahead of background ones."""

        focused = self._is_focused(session_key)
        async with self._slot_condition:
            if focused:
                self._focus_waiting.add(session_key or "")
            try:
                await self._slot_condition.wait_for(
                    lambda: self._active < self.max_concurrent_sessions
                    and (focused or not self._focus_waiting)
                )
                self._active += 1
            finally:
                self._focus_waiting.discard(session_key or "")

    async def _release_slot(self) -> None:
        async with self._slot_condition:
            self._active = max(0, self._active - 1)
            self._slot_condition.notify_all()

    async def submit(self, session_id: str, revision: int | None = None) -> asyncio.Task[None]:
        """Schedule or reschedule a decision, preserving the max-wait deadline."""

        session = self.store.get_session(session_id)
        if session is None:
            raise ValueError("session not found")
        target_revision = int(revision or session["revision"])
        existing = self._pending.get(session_id)
        first_enqueued_at = existing.first_enqueued_at if existing else time.monotonic()
        if existing and not existing.task.done():
            existing.task.cancel()
        elapsed = time.monotonic() - first_enqueued_at
        quiet_ms = self.quiet_window_ms // 3 if self._is_focused(str(session["session_key"])) else self.quiet_window_ms
        quiet_seconds = quiet_ms / 1000
        max_wait_seconds = self.max_wait_ms / 1000
        delay = max(0.0, min(quiet_seconds, max_wait_seconds - elapsed))
        task = asyncio.create_task(
            self._run(session_id, target_revision, delay),
            name=f"decision-{session_id}-{target_revision}",
        )
        self._pending[session_id] = PendingDecision(
            session_id=session_id,
            revision=target_revision,
            first_enqueued_at=first_enqueued_at,
            task=task,
        )
        return task

    async def run_now(self, session_id: str) -> None:
        """Bypass the quiet window; useful for tests and operator retries."""

        session = self.store.get_session(session_id)
        if session is None:
            raise ValueError("session not found")
        await self._make_decision(session_id, int(session["revision"]))

    async def refresh_if_pending(self, session_id: str, revision: int | None = None) -> None:
        """Re-run an already queued decision after non-message context updates."""

        existing = self._pending.get(session_id)
        if existing is None or existing.task.done():
            return
        await self.submit(session_id, revision)

    async def _run(self, session_id: str, revision: int, delay: float) -> None:
        try:
            if delay:
                await asyncio.sleep(delay)
            session = self.store.get_session(session_id)
            session_key = str(session["session_key"]) if session else None
            await self._acquire_slot(session_key)
            try:
                current = self.store.get_session(session_id)
                if current is None or int(current["revision"]) != revision:
                    log_event(
                        LOGGER,
                        logging.INFO,
                        "decision.scheduler.stale_revision_discarded",
                        session_id=session_id,
                        scheduled_revision=revision,
                    )
                    return
                await self._make_decision(session_id, revision)
            finally:
                await self._release_slot()
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # noqa: BLE001 - scheduler must survive one bad session
            log_event(
                LOGGER,
                logging.WARNING,
                "decision.scheduler.failed",
                session_id=session_id,
                error_type=type(exc).__name__,
            )

    async def _make_decision(self, session_id: str, revision: int) -> dict[str, Any] | None:
        session = self.store.get_session(session_id)
        if session is None:
            return None
        existing = [
            decision for decision in self.store.list_decisions(session_id)
            if int(decision["input_revision"]) == revision and decision["policy_version"] == self.policy_version
        ]
        if existing:
            return existing[0]
        messages = self.store.list_session_messages_for_context(
            session_id,
            max_chars=raw_history_max_chars(),
            max_items=raw_history_max_items(),
        )
        customer_messages = [item for item in messages if item.get("actor_type") == "customer"]
        latest = customer_messages[-1] if customer_messages else (messages[-1] if messages else None)
        conversation_id = str(session["conversation_id"])
        account_id = str(session["account_id"])
        conversation = (
            self.store.get_conversation(
                conversation_id,
                platform=str(session["platform"]),
                shop_id=str(session["shop_id"]),
                account_id=account_id,
            )
            or {}
        )
        attachments: list[str] = []
        latest_attachments: list[Attachment] = []
        seen_attachment_ids: set[str] = set()
        # Look back over the most recent customer turns (newest first) so a text
        # follow-up can still see the photo the customer sent earlier.
        for item in reversed(customer_messages[-6:]):
            for raw in item.get("attachments") or []:
                if not isinstance(raw, dict) or not raw.get("attachment_id"):
                    continue
                try:
                    attachment = Attachment.model_validate(raw)
                except ValueError:
                    continue
                if attachment.attachment_id in seen_attachment_ids:
                    continue
                seen_attachment_ids.add(attachment.attachment_id)
                attachments.append(attachment.attachment_id)
                latest_attachments.append(attachment)
                if len(attachments) >= _MAX_ATTACHMENT_IMAGES:
                    break
            if len(attachments) >= _MAX_ATTACHMENT_IMAGES:
                break
        latest_event_id = str(latest.get("event_id") or "") if latest else ""
        prior_messages = [
            item for item in messages
            if not latest_event_id or str(item.get("event_id") or "") != latest_event_id
        ]
        message_text = str((latest or {}).get("text") or "请根据会话上下文生成客服处理建议。")
        relevant_order_ids = resolve_relevant_order_ids(conversation, message_text)
        tenant_id = str(conversation.get("tenant_id") or "default")
        request = DecisionRequest(
            tenant_id=tenant_id,
            platform=str(session["platform"]),
            shop_id=str(session["shop_id"]),
            account_id=account_id,
            conversation_id=conversation_id,
            message=message_text,
            order_ids=relevant_order_ids,
            restrict_order_ids=True,
            product_ids=[str(item) for item in conversation.get("product_ids", [])],
            attachment_ids=attachments,
            attachments=latest_attachments,
            reply_count=_auto_reply_count(),
            context_revision=revision,
            history_summary=build_turn_history_summary(self.store, session_id),
            trace_id=str((latest or {}).get("trace_id") or "") or None,
            history=[
                DecisionHistoryItem(
                    message_id=str(item.get("source_message_id") or "") or None,
                    actor_type=str(item.get("actor_type") or "system"),
                    actor_id=str(item["actor_id"]) if item.get("actor_id") else None,
                    occurred_at=str(item.get("occurred_at") or "") or None,
                    text=str(item.get("text") or ""),
                    attachment_count=len(item.get("attachments") or []),
                )
                for item in prior_messages
            ],
        )
        try:
            result = await asyncio.wait_for(
                self.decision_service.decide(request), timeout=self.decision_timeout_ms / 1000
            )
        except TimeoutError:
            log_event(
                LOGGER,
                logging.WARNING,
                "decision.scheduler.timeout",
                session_id=session_id,
                timeout_ms=self.decision_timeout_ms,
            )
            # Never drop a timed-out decision silently: persist a safe local
            # clarification draft and push it with an explicit ack signal.
            fallback_reply = "亲亲 您反馈的情况我们收到了，我正在帮您核对订单与处理进度，核实清楚后马上回复您，请稍等一下哈🙏"
            timeout_result = DecisionResponse(
                decision="ask",
                reply_draft=fallback_reply,
                reply_drafts=[fallback_reply],
                recommended_action="人工核对进度",
                action_steps=["模型响应超时，已生成本地安全兜底草稿", "人工核实最新订单/物流状态后再发送"],
                reply_cautions=["本轮模型决策超时，草稿为本地安全兜底话术，发送前请人工核对最新情况。"],
                evidence_ids=[],
                missing_facts=["模型决策超时，未完成实时检索"],
                risk_flags=["llm_timeout"],
                operator_signals=[
                    OperatorSignal(
                        kind="present",
                        code="LLM_TIMEOUT",
                        severity="warning",
                        message=f"模型决策超过 {self.decision_timeout_ms}ms 未返回，已保存本地兜底草稿，请人工确认后发送。",
                        requires_ack=True,
                    )
                ],
                knowledge_snapshot=self.store.knowledge_snapshot_id(tenant_id),
                context_revision=revision,
                generation_status="local_timeout_fallback",
            )
            result = timeout_result
        payload = result.model_dump()
        payload["context_revision"] = revision
        payload["trace_id"] = request.trace_id
        saved = self.store.save_decision(
            session_id=session_id,
            input_revision=revision,
            policy_version=self.policy_version,
            result=payload,
            trace_id=request.trace_id,
        )
        self._schedule_summary_update(session_id)
        if saved is None or self.hub is None:
            return saved
        await create_and_publish_push(
            self.store,
            self.hub,
            session_id=session_id,
            session_key=str(session["session_key"]),
            decision_id=str(saved["decision_id"]),
            payload=payload,
            revision=revision,
        )
        return saved

    def _schedule_summary_update(self, session_id: str) -> None:
        """Refresh the rolling summary off the critical decision path."""

        previous = self._summary_tasks.get(session_id)
        if previous and not previous.done():
            return
        task = asyncio.create_task(
            self._run_summary_update(session_id), name=f"history-summary-{session_id}"
        )
        self._summary_tasks[session_id] = task

    async def _run_summary_update(self, session_id: str) -> str | None:
        try:
            return await maybe_update_history_summary(
                self.store, session_id, gateway=self.llm_gateway
            )
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # noqa: BLE001 - summary is strictly best-effort
            log_event(
                LOGGER,
                logging.WARNING,
                "decision.summary.failed",
                session_id=session_id,
                error_type=type(exc).__name__,
            )
            return None
