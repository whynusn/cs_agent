"""Autonomous ReAct decision runtime with bounded, hook-guarded tools.

Inspired by minimal agent harnesses (FreeHand's single ReAct loop and
pi-agent-core's tool-call lifecycle): the model chooses when to call tools and
when to emit the final customer reply.  The runtime keeps a small, auditable
surface -- argument validation, before/after tool hooks, per-tool timeouts,
output truncation, turn/tool budgets, and a meter fed back to the model --
while preserving the customer-service safety invariants of the deterministic
graph runtime.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import re
import time
from typing import Any

from cs_agent.core.logging import log_event
from cs_agent.decision.context import (
    fact_consistency_issues,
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
from cs_agent.decision.fact_source import fact_freshness_cautions
from cs_agent.decision.tools import (
    AgentTool,
    FunctionTool,
    ToolContext,
    ToolResult,
    _builtin_tools,
    load_configured_http_tools,
)
from cs_agent.knowledge.retrieval import retrieve
from cs_agent.llm.gateway import LLMGateway
from cs_agent.llm.legacy import decision_prompt
from cs_agent.schemas import DecisionRequest, DecisionResponse, KnowledgeUnit, OperatorSignal
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)

_DEFAULT_MAX_TURNS = 4
_DEFAULT_MAX_TOOL_CALLS = 8
_DEFAULT_MAX_TOOL_OUTPUT_CHARS = 4000
_DEFAULT_SEARCH_LIMIT = 5
_FENCE_RE = re.compile(r"```(?:json)?\s*(.*?)```", re.DOTALL)


def _env_int(name: str, default: int, *, low: int = 1, high: int = 1000) -> int:
    raw = os.getenv(name, "").strip()
    if not raw:
        return default
    try:
        return max(low, min(high, int(raw)))
    except ValueError:
        return default


def _parse_action(raw: str) -> dict[str, Any] | None:
    """Parse a model turn as one JSON action object, tolerating code fences."""

    text = raw.strip()
    fenced = _FENCE_RE.search(text)
    if fenced:
        text = fenced.group(1).strip()
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        start = text.find("{")
        end = text.rfind("}")
        if start < 0 or end <= start:
            return None
        try:
            parsed = json.loads(text[start : end + 1])
        except json.JSONDecodeError:
            return None
    return parsed if isinstance(parsed, dict) else None


def _truncate_middle(text: str, limit: int) -> str:
    if len(text) <= limit:
        return text
    marker = "\n…[truncated]…\n"
    budget = max(2, limit - len(marker))
    head = budget // 2
    tail = budget - head
    return text[:head] + marker + text[-tail:]


def _tool_specs(tools: list[AgentTool]) -> list[dict[str, Any]]:
    return [
        {
            "name": tool.name,
            "description": tool.description,
            "timeout_seconds": tool.timeout_seconds,
            "parameters": getattr(tool, "parameters", None)
            or {"type": "object", "properties": {}, "additionalProperties": False},
        }
        for tool in tools
    ]


class _KnowledgeSearchTool(FunctionTool):
    """Published, shop-scoped knowledge retrieval exposed to the ReAct model."""

    def __init__(self, store: SQLiteStore, request: DecisionRequest, product_ids: list[str]) -> None:
        self.store = store
        self.request = request
        self.product_ids = product_ids
        super().__init__(
            name="knowledge_search",
            description="检索本店铺已发布的知识/SOP，返回标题、正文、约束与风险标记。",
            func=self._search,
            timeout_seconds=3.0,
        )
        self._last_arguments: dict[str, Any] = {}
        self.parameters = {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "客户问题或关键词"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 8},
            },
            "required": ["query"],
            "additionalProperties": False,
        }
        self.found: list[KnowledgeUnit] = []

    def _search(self, context: ToolContext) -> dict[str, Any]:
        args = self._last_arguments
        query = str(args.get("query") or context.message).strip()
        limit = max(1, min(8, int(args.get("limit") or _DEFAULT_SEARCH_LIMIT)))
        units = self.store.list_knowledge(
            tenant_id=self.request.tenant_id,
            status="published",
            shop_id=self.request.shop_id,
            product_ids=self.product_ids,
        )
        hits = retrieve(query, units, limit=limit)
        self.found.extend(hit for hit in hits if all(hit.knowledge_id != item.knowledge_id for item in self.found))
        return {
            "query": query,
            "results": [
                {
                    "knowledge_id": unit.knowledge_id,
                    "title": unit.title,
                    "content": unit.content,
                    "constraints": unit.constraints,
                    "conditions": unit.conditions,
                    "risk_flags": unit.risk_flags,
                }
                for unit in hits
            ],
        }


class ReactDecisionService:
    """Run one bounded ReAct loop for a customer-service decision."""

    def __init__(
        self,
        store: SQLiteStore,
        *,
        gateway: LLMGateway | None = None,
        tool_registry=None,
    ) -> None:
        self.store = store
        self.gateway = gateway or LLMGateway.for_store(store)
        self._http_tools = tool_registry or load_configured_http_tools()

    def _registry(
        self, request: DecisionRequest, product_ids: list[str]
    ) -> tuple[Any, _KnowledgeSearchTool, list[AgentTool]]:
        from cs_agent.decision.tools import AgentToolRegistry

        knowledge_tool = _KnowledgeSearchTool(self.store, request, product_ids)
        tools: list[AgentTool] = [knowledge_tool, *_builtin_tools(), *self._http_tools]
        return AgentToolRegistry(tools), knowledge_tool, tools

    async def decide(
        self,
        request: DecisionRequest,
        *,
        on_stage=None,
        on_token=None,
        on_partial=None,
    ) -> DecisionResponse:
        started = time.monotonic()
        max_turns = _env_int("CS_AGENT_REACT_MAX_TURNS", _DEFAULT_MAX_TURNS, low=1, high=12)
        max_tool_calls = _env_int("CS_AGENT_REACT_MAX_TOOL_CALLS", _DEFAULT_MAX_TOOL_CALLS, low=1, high=32)
        max_output = _env_int("CS_AGENT_REACT_MAX_TOOL_OUTPUT_CHARS", _DEFAULT_MAX_TOOL_OUTPUT_CHARS, low=200, high=40000)
        conversation = (
            self.store.get_conversation(
                request.conversation_id,
                platform=request.platform,
                shop_id=request.shop_id,
                account_id=request.account_id,
            )
            or {}
        )
        if request.restrict_order_ids:
            order_ids = [str(item).strip() for item in request.order_ids if str(item).strip()]
        else:
            order_ids = [str(item) for item in (request.order_ids or conversation.get("order_ids", []))]
        facts = selected_facts(conversation, order_ids)
        conversation_product_ids = [str(item) for item in (conversation.get("product_ids") or [])]
        product_ids = list(dict.fromkeys([*request.product_ids, *conversation_product_ids]))

        signals: list[OperatorSignal] = []
        missing_facts: list[str] = []
        if len(order_ids) > 1 or (not order_ids and any(
            token in request.message for token in ("订单", "物流", "发货", "退款", "售后", "快递")
        )):
            missing_facts.append("订单关联未完成")
            signals.append(
                OperatorSignal(
                    kind="report",
                    code="ORDER_LINK_REQUIRED",
                    severity="warning",
                    message="系统未完成订单关联，请检查平台接入层或会话上下文。",
                    requires_ack=True,
                )
            )
        for issue in fact_consistency_issues(conversation, order_ids):
            if issue not in missing_facts:
                missing_facts.append(issue)
        if request.attachment_ids:
            signals.append(
                OperatorSignal(
                    kind="report",
                    code="ATTACHMENT_REVIEW_REQUIRED",
                    severity="warning",
                    message="请先判断附件是聊天截图还是商品细节图；聊天截图不能替代商品问题取证。",
                    requires_ack=True,
                )
            )

        image_data_urls = await _load_attachment_images(request.attachment_ids, request.attachments)
        image_unavailable = bool(request.attachment_ids) and not image_data_urls
        if image_unavailable:
            missing_facts.append("客户图片未能加载，不能推断图片内容，请人工查看原图。")
            signals.append(
                OperatorSignal(
                    kind="report",
                    code="IMAGE_UNAVAILABLE",
                    severity="warning",
                    message="客户图片未能加载，已依据文字上下文生成建议，请人工查看原始图片。",
                    requires_ack=True,
                )
            )

        # Deterministic retrieval seeds the risk checks and acts as a safety net
        # if the model chooses not to search knowledge.
        base_query = retrieval_query(request.message, request.history, facts)
        published = self.store.list_knowledge(
            tenant_id=request.tenant_id,
            status="published",
            shop_id=request.shop_id,
            product_ids=product_ids,
        )
        fallback_candidates = retrieve(base_query, published, limit=5)
        registry, knowledge_tool, tools = self._registry(request, product_ids)
        tool_context = ToolContext(
            request=request,
            store=self.store,
            conversation=conversation,
            order_ids=order_ids,
            product_ids=product_ids,
            candidates=fallback_candidates,
            image_data_urls=image_data_urls,
        )

        base_system, base_user = decision_prompt(
            request.message,
            knowledge_evidence(fallback_candidates),
            conversation,
            request.reply_count,
            image_data_urls,
            history=[item.model_dump() for item in request.history],
            tool_results=[],
            order_ids=order_ids,
            product_ids=product_ids,
            missing_facts=missing_facts,
            risk_flags=[],
            reply_cautions=_reply_cautions(
                fallback_candidates[:3], order_ids, bool(request.attachment_ids),
                _topic(request.message, fallback_candidates[0] if fallback_candidates else None), None,
            ),
            attachment_count=len(request.attachment_ids),
            history_summary=request.history_summary,
        )
        system = base_system + self._react_protocol(_tool_specs(tools), max_turns)
        transcript = str(base_user)
        tool_results: list[dict[str, Any]] = []
        tool_calls = 0
        final_reply: str | None = None
        generation_status = "local_grounded"
        model_name: str | None = None
        llm_available = bool(self.store.list_llm_endpoints(enabled_only=True)) or (
            getattr(self.gateway, "complete_with_legacy_fallback", None) is not None
        )

        if on_stage:
            await on_stage("ReAct 循环已启动")
        if llm_available:
            for turn in range(1, max_turns + 1):
                try:
                    raw = await self.gateway.complete_with_legacy_fallback(
                        system=system, user=transcript, capability="decision", purpose="react_decision"
                    )
                except Exception as exc:  # noqa: BLE001 - deterministic fallback below
                    log_event(
                        LOGGER,
                        logging.WARNING,
                        "agent.react.llm_failed",
                        error_type=type(exc).__name__,
                    )
                    signals.append(
                        OperatorSignal(
                            kind="report",
                            code="LLM_FALLBACK",
                            severity="warning",
                            message="模型端点暂不可用，已回退到本地草稿。",
                        )
                    )
                    break
                model_name = self.gateway.last_model_name
                action = _parse_action(raw)
                if action is None:
                    # A plain-text response is treated as the final customer reply.
                    final_reply = raw.strip()
                    generation_status = "llm_grounded"
                    break
                tool_name = action.get("tool")
                if tool_name is None and "final_reply" in action:
                    final_reply = str(action.get("final_reply") or "").strip()
                    generation_status = "llm_grounded" if final_reply else generation_status
                    break
                tool_calls += 1
                result = await self._execute_tool(
                    registry,
                    tool_context,
                    knowledge_tool,
                    action,
                    tool_calls=tool_calls,
                    max_tool_calls=max_tool_calls,
                    max_output=max_output,
                )
                tool_results.append(result.as_dict())
                meter = {
                    "turn": turn,
                    "max_turns": max_turns,
                    "tool_calls": tool_calls,
                    "max_tool_calls": max_tool_calls,
                    "elapsed_ms": int((time.monotonic() - started) * 1000),
                }
                transcript += (
                    f"\n\n--- [turn {turn} tool_result] ---\n"
                    + json.dumps({"tool_result": result.as_dict(), "meter": meter}, ensure_ascii=False)
                    + "\n继续：调用下一个工具，或输出 {\"final_reply\": \"...\"} 结束。"
                )
                log_event(
                    LOGGER,
                    logging.INFO,
                    "agent.react.tool",
                    conversation_id=request.conversation_id,
                    tool=str(tool_name or ""),
                    status=result.status,
                    turn=turn,
                )
            if final_reply:
                if on_token:
                    for index in range(0, len(final_reply), 12):
                        await on_token(final_reply[index : index + 12])
                elif on_stage:
                    await on_stage("ReAct 草稿生成完成")

        evidence_units = knowledge_tool.found or fallback_candidates
        primary = evidence_units[:3]
        risk_flags = {flag for unit in primary for flag in unit.risk_flags}
        best = next((unit for unit in evidence_units if unit.kind in _REPLY_KINDS), None)
        deterministic_draft = _clean_reply(best.content if best and best.kind in _REPLY_KINDS else None)
        reply_draft = _clean_reply(final_reply) or deterministic_draft
        reply_drafts = (
            _split_replies(reply_draft, request.reply_count)
            if generation_status == "llm_grounded"
            else _local_reply_variants(reply_draft, request.reply_count)
        ) if reply_draft else []
        if not reply_draft:
            reply_draft = _clarifying_reply(request, order_ids)
            reply_drafts = _local_reply_variants(reply_draft, request.reply_count)

        if any(unit.kind in {"template", "rule", "parameter"} and "补偿" in unit.content for unit in primary) and "补偿" in reply_draft:
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="MANUAL_AMOUNT_REQUIRED",
                    severity="warning",
                    message="如果方案涉及补偿，请填写已授权的实际金额。",
                    requires_ack=True,
                )
            )
        if "high_risk_claim" in risk_flags:
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="KNOWLEDGE_REVIEW_REQUIRED",
                    severity="high",
                    message="命中的知识包含高风险表述，发送前需要人工复核。",
                    requires_ack=True,
                )
            )
        if reply_draft:
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="REPLY_DRAFT_READY",
                    severity="info",
                    message="已生成客户可读草稿，请完成上方确认项后发送。",
                )
            )

        cautions = _reply_cautions(
            primary, order_ids, bool(request.attachment_ids), _topic(request.message, best), reply_draft
        )
        if image_unavailable:
            cautions.append("图片未能加载，请人工核对原图后再发送。")
        cautions = list(dict.fromkeys([*cautions, *fact_freshness_cautions(conversation)]))
        output_risks = sorted(
            flag
            for flag in risk_flags
            if flag != "requires_verified_slot" or any("占位" in caution or "真实物流" in caution for caution in cautions)
        )
        context_revision = (
            request.context_revision
            if request.context_revision is not None
            else int(conversation.get("context_revision", 0))
        )
        return DecisionResponse(
            decision="present" if reply_draft and not missing_facts else "ask",
            reply_draft=reply_draft,
            reply_drafts=reply_drafts,
            recommended_action=_recommended_action(request, best, order_ids, facts),
            action_steps=_action_steps(request, best, order_ids, facts),
            reply_cautions=cautions,
            evidence_ids=[unit.knowledge_id for unit in evidence_units],
            missing_facts=missing_facts,
            risk_flags=output_risks,
            operator_signals=signals,
            knowledge_snapshot="sqlite-local",
            context_revision=context_revision,
            model_name=model_name,
            generation_status=generation_status,
            tool_results=tool_results,
        )

    @staticmethod
    def _react_protocol(specs: list[dict[str, Any]], max_turns: int) -> str:
        return (
            "\n\n[ReAct 工具协议]\n"
            "你可以自主调用工具核查事实或检索知识，也可以在信息足够时直接给出最终回复。"
            f"最多 {max_turns} 轮。每一轮只输出一个 JSON 对象，不要输出解释或 Markdown：\n"
            '调用工具：{"tool": "工具名", "arguments": {...}}\n'
            '结束回复：{"final_reply": "可直接发给客户的中文纯文本"}\n'
            "若工具返回错误，可修正参数重试或基于已有事实结束。绝不编造工具未返回的数据。"
            "工具结果来自会话快照或本地查询，可能不是平台实时状态。\n"
            "可用工具：\n" + json.dumps(specs, ensure_ascii=False)
        )

    async def _execute_tool(
        self,
        registry,
        context: ToolContext,
        knowledge_tool: _KnowledgeSearchTool,
        action: dict[str, Any],
        *,
        tool_calls: int,
        max_tool_calls: int,
        max_output: int,
    ) -> ToolResult:
        name = str(action.get("tool") or "").strip()
        args = action.get("arguments") or {}
        if tool_calls > max_tool_calls:
            return ToolResult(tool=name, status="error", message="工具调用次数已达上限，请直接给出最终回复。")
        tool = registry.get(name)
        if tool is None:
            return ToolResult(tool=name, status="error", message=f"工具 {name} 不存在，请从可用工具中选择。")
        if not isinstance(args, dict):
            return ToolResult(tool=name, status="error", message="arguments 必须是 JSON 对象；工具未执行。")
        if name == "knowledge_search":
            knowledge_tool._last_arguments = args
        started = time.perf_counter()
        try:
            result = await asyncio.wait_for(tool.run(context), timeout=tool.timeout_seconds)
        except TimeoutError:
            return ToolResult(tool=name, status="error", message=f"工具执行超时（{tool.timeout_seconds:g}s）")
        except Exception as exc:  # noqa: BLE001 - return an actionable error to the model
            return ToolResult(tool=name, status="error", message=f"工具执行失败：{type(exc).__name__}")
        result.duration_ms = int((time.perf_counter() - started) * 1000)
        if result.status == "ok" and result.data:
            serialized = json.dumps(result.data, ensure_ascii=False)
            if len(serialized) > max_output:
                result.data = {"_truncated": True, "preview": _truncate_middle(serialized, max_output)}
                result.message = f"工具输出已截断至 {max_output} 字符。"
        return result
