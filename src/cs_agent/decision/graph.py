"""LangGraph-backed decision runtime for the customer-service agent."""

from __future__ import annotations

import logging
import os
from collections.abc import Awaitable, Callable
from typing import Any, Protocol, TypedDict

from langgraph.graph import END, START, StateGraph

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
from cs_agent.decision.legacy import DecisionService
from cs_agent.decision.tools import AgentToolRegistry, ToolContext, default_tool_registry
from cs_agent.knowledge.retrieval import retrieve
from cs_agent.llm.gateway import LLMGateway
from cs_agent.llm.legacy import LLMService
from cs_agent.schemas import DecisionRequest, DecisionResponse, KnowledgeUnit, OperatorSignal
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)

StageCallback = Callable[[str], Awaitable[None]]
TokenCallback = Callable[[str], Awaitable[None]]
PartialCallback = Callable[[dict[str, object]], Awaitable[None]]


class DecisionRuntime(Protocol):
    """Common interface used by the scheduler and decision API."""

    async def decide(
        self,
        request: DecisionRequest,
        *,
        on_stage: StageCallback | None = None,
        on_token: TokenCallback | None = None,
        on_partial: PartialCallback | None = None,
    ) -> DecisionResponse: ...


class AgentState(TypedDict, total=False):
    """State flowing through the customer-service decision graph."""

    request: DecisionRequest
    on_stage: StageCallback | None
    on_token: TokenCallback | None
    on_partial: PartialCallback | None

    units: list[KnowledgeUnit]
    candidates: list[KnowledgeUnit]
    conversation: dict[str, Any]
    order_ids: list[str]
    facts: list[dict[str, Any]]
    signals: list[OperatorSignal]
    missing_facts: list[str]
    risk_flags: set[str]

    primary: list[KnowledgeUnit]
    amount_candidate: bool
    best: KnowledgeUnit | None
    generation_candidates: list[KnowledgeUnit]
    has_attachment: bool
    image_data_urls: list[str]
    image_unavailable: bool

    planned_tools: list[str]
    tool_results: list[dict[str, Any]]

    reply_draft: str | None
    reply_drafts: list[str]
    generation_status: str
    model_name: str | None
    streamed_text: str

    result: DecisionResponse | None


class LangGraphDecisionService:
    """Run the grounded customer-service decision flow as a LangGraph state machine."""

    def __init__(
        self,
        store: SQLiteStore,
        *,
        tool_registry: AgentToolRegistry | None = None,
        llm_gateway: LLMGateway | None = None,
    ) -> None:
        self.store = store
        self.tool_registry = tool_registry or default_tool_registry()
        self.llm_gateway = llm_gateway or LLMGateway.for_store(store)
        self._graph = self._build_graph()

    @staticmethod
    def graph_definition() -> dict[str, Any]:
        """Return the static graph structure for diagnostics and UI display."""

        return {
            "entry": "load_context",
            "nodes": [
                {"name": "load_context", "purpose": "读取会话、订单、附件和知识库"},
                {"name": "retrieve_knowledge", "purpose": "检索已发布知识证据"},
                {"name": "assess_risk", "purpose": "识别高风险知识和人工确认项"},
                {"name": "select_evidence", "purpose": "选择生成证据并注入图片上下文"},
                {"name": "plan_tools", "purpose": "根据会话事实选择外部工具"},
                {"name": "execute_tools", "purpose": "执行工具并隔离失败"},
                {"name": "emit_partial", "purpose": "先输出确定性操作建议"},
                {"name": "generate_draft", "purpose": "生成客服可读回复草稿"},
                {"name": "finalize", "purpose": "汇总信号、风险和最终决策"},
            ],
            "edges": [
                ["load_context", "retrieve_knowledge"],
                ["retrieve_knowledge", "assess_risk"],
                ["assess_risk", "select_evidence"],
                ["select_evidence", "plan_tools"],
                ["execute_tools", "emit_partial"],
                ["emit_partial", "generate_draft"],
                ["generate_draft", "finalize"],
                ["finalize", END],
            ],
            "conditional_edges": [
                {
                    "source": "plan_tools",
                    "true": "execute_tools",
                    "false": "emit_partial",
                    "condition": "planned_tools 非空",
                }
            ],
        }

    def _build_graph(self):
        graph = StateGraph(AgentState)
        graph.add_node("load_context", self._load_context)
        graph.add_node("retrieve_knowledge", self._retrieve_knowledge)
        graph.add_node("assess_risk", self._assess_risk)
        graph.add_node("select_evidence", self._select_evidence)
        graph.add_node("plan_tools", self._plan_tools)
        graph.add_node("execute_tools", self._execute_tools)
        graph.add_node("emit_partial", self._emit_partial)
        graph.add_node("generate_draft", self._generate_draft)
        graph.add_node("finalize", self._finalize)

        graph.add_edge(START, "load_context")
        graph.add_edge("load_context", "retrieve_knowledge")
        graph.add_edge("retrieve_knowledge", "assess_risk")
        graph.add_edge("assess_risk", "select_evidence")
        graph.add_edge("select_evidence", "plan_tools")
        graph.add_conditional_edges(
            "plan_tools",
            lambda state: "execute_tools" if state.get("planned_tools") else "emit_partial",
            {"execute_tools": "execute_tools", "emit_partial": "emit_partial"},
        )
        graph.add_edge("execute_tools", "emit_partial")
        graph.add_edge("emit_partial", "generate_draft")
        graph.add_edge("generate_draft", "finalize")
        graph.add_edge("finalize", END)
        return graph.compile()

    async def decide(
        self,
        request: DecisionRequest,
        *,
        on_stage: StageCallback | None = None,
        on_token: TokenCallback | None = None,
        on_partial: PartialCallback | None = None,
    ) -> DecisionResponse:
        """Execute one grounded decision through the LangGraph runtime."""

        initial_state: AgentState = {
            "request": request,
            "on_stage": on_stage,
            "on_token": on_token,
            "on_partial": on_partial,
            "signals": [],
            "missing_facts": [],
            "risk_flags": set(),
            "generation_status": "local_grounded",
            "streamed_text": "",
            "reply_drafts": [],
            "planned_tools": [],
            "tool_results": [],
            "result": None,
        }
        final_state = await self._graph.ainvoke(initial_state, config={"recursion_limit": 16})
        result = final_state.get("result")
        if result is None:
            raise RuntimeError("agent_graph_did_not_finish")
        return result

    async def _stage(self, state: AgentState, message: str) -> None:
        callback = state.get("on_stage")
        if callback:
            await callback(message)

    async def _load_context(self, state: AgentState) -> dict[str, Any]:
        request = state["request"]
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
        facts = selected_facts(conversation, order_ids)
        signals: list[OperatorSignal] = []
        missing_facts: list[str] = []

        if len(order_ids) > 1 or (not order_ids and has_order_intent(request.message)):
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

        await self._stage(state, "已读取会话上下文")
        log_event(
            LOGGER,
            logging.INFO,
            "agent.graph.context_loaded",
            conversation_id=request.conversation_id,
            order_count=len(order_ids),
            attachment_count=len(request.attachment_ids),
        )
        return {
            "conversation": conversation,
            "order_ids": order_ids,
            "facts": facts,
            "signals": signals,
            "missing_facts": missing_facts,
        }

    async def _retrieve_knowledge(self, state: AgentState) -> dict[str, Any]:
        request = state["request"]
        conversation = state.get("conversation", {})
        conversation_product_ids = [str(item) for item in (conversation.get("product_ids") or [])]
        product_ids = list(dict.fromkeys([*request.product_ids, *conversation_product_ids]))
        units = self.store.list_knowledge(
            tenant_id=request.tenant_id,
            status="published",
            shop_id=request.shop_id,
            product_ids=product_ids,
        )
        facts = state.get("facts")
        if facts is None:
            facts = selected_facts(state.get("conversation", {}), state.get("order_ids", []))
        query = retrieval_query(request.message, request.history, facts)
        candidates = retrieve(query, units, limit=5)
        await self._stage(state, f"已筛选 {len(candidates)} 条相关知识")
        return {"units": units, "candidates": candidates}

    async def _assess_risk(self, state: AgentState) -> dict[str, Any]:
        candidates = state.get("candidates", [])
        primary = candidates[:3]
        risk_flags = {flag for unit in primary for flag in unit.risk_flags}
        amount_candidate = any(
            unit.kind in {"template", "rule", "parameter"} and "补偿" in unit.content for unit in primary
        )
        signals = list(state.get("signals", []))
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
        return {
            "primary": primary,
            "risk_flags": risk_flags,
            "amount_candidate": amount_candidate,
            "signals": signals,
        }

    async def _select_evidence(self, state: AgentState) -> dict[str, Any]:
        request = state["request"]
        candidates = list(state.get("candidates", []))
        units = state.get("units", [])
        reply_sources = [unit for unit in candidates if unit.kind in _REPLY_KINDS]
        best = reply_sources[0] if reply_sources else (candidates[0] if candidates else None)
        generation_candidates = reply_sources[:3]
        has_attachment = bool(request.attachment_ids)
        image_data_urls = await _load_attachment_images(request.attachment_ids, request.attachments)
        primary = state.get("primary", [])
        risk_flags = state.get("risk_flags", set())
        amount_candidate = state.get("amount_candidate", False)

        if image_data_urls:
            # Image-only input has no OCR text for lexical retrieval. Keep the
            # reviewed workmanship template available for vision generation.
            image_templates = [
                unit
                for unit in units
                if unit.kind == "template"
                and any(token in f"{unit.title} {unit.trigger}" for token in ("做工", "瑕疵", "破损"))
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
            primary = candidates[:3]
            risk_flags = {flag for unit in primary for flag in unit.risk_flags}
            amount_candidate = any(
                unit.kind in {"template", "rule", "parameter"} and "补偿" in unit.content for unit in primary
            )
            reply_sources = [unit for unit in candidates if unit.kind in _REPLY_KINDS]
            best = reply_sources[0] if reply_sources else (candidates[0] if candidates else None)
            generation_candidates = reply_sources[:3]

        signals = list(state.get("signals", []))
        image_unavailable = has_attachment and not image_data_urls
        if image_unavailable and not any(
            signal.code == "IMAGE_UNAVAILABLE" for signal in signals
        ):
            signals.append(
                OperatorSignal(
                    kind="report",
                    code="IMAGE_UNAVAILABLE",
                    severity="warning",
                    message="客户图片未能加载，已依据文字上下文生成建议，请人工查看原始图片。",
                    requires_ack=True,
                )
            )
        if "high_risk_claim" in risk_flags and not any(
            signal.code == "KNOWLEDGE_REVIEW_REQUIRED" for signal in signals
        ):
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="KNOWLEDGE_REVIEW_REQUIRED",
                    severity="high",
                    message="命中的知识包含高风险表述，发送前需要人工复核。",
                    requires_ack=True,
                )
            )

        return {
            "candidates": candidates,
            "primary": primary,
            "risk_flags": risk_flags,
            "amount_candidate": amount_candidate,
            "best": best,
            "generation_candidates": generation_candidates,
            "has_attachment": has_attachment,
            "image_data_urls": image_data_urls,
            "image_unavailable": image_unavailable,
            "signals": signals,
        }

    def _tool_context(self, state: AgentState) -> ToolContext:
        """Build the read-only context handed to agent tools."""

        request = state["request"]
        conversation = state.get("conversation", {})
        conversation_product_ids = [str(item) for item in (conversation.get("product_ids") or [])]
        product_ids = list(dict.fromkeys([*request.product_ids, *conversation_product_ids]))
        return ToolContext(
            request=request,
            store=self.store,
            conversation=conversation,
            order_ids=state.get("order_ids", []),
            product_ids=product_ids,
            candidates=state.get("candidates", []),
            image_data_urls=state.get("image_data_urls", []),
        )

    async def _plan_tools(self, state: AgentState) -> dict[str, Any]:
        """Select tools relevant to the current grounded decision."""

        context = self._tool_context(state)
        tools = self.tool_registry.select(context)
        names = [tool.name for tool in tools]
        await self._stage(state, f"已选择 {len(names)} 个外部工具" if names else "无需外部工具")
        log_event(
            LOGGER,
            logging.INFO,
            "agent.graph.tools_planned",
            conversation_id=state["request"].conversation_id,
            tools=names,
        )
        return {"planned_tools": names}

    async def _execute_tools(self, state: AgentState) -> dict[str, Any]:
        """Execute selected tools; failures are converted into tool results."""

        context = self._tool_context(state)
        planned = state.get("planned_tools", [])
        results = await self.tool_registry.execute(context, names=planned)
        serialized = [result.as_dict() for result in results]
        failed = sum(1 for item in serialized if item["status"] == "error")
        await self._stage(state, f"外部工具执行完成：{len(serialized)} 个，失败 {failed} 个")
        return {"tool_results": serialized}

    async def _emit_partial(self, state: AgentState) -> dict[str, Any]:
        request = state["request"]
        best = state.get("best")
        order_ids = state.get("order_ids", [])
        missing_facts = state.get("missing_facts", [])
        partial = {
            "recommended_action": _recommended_action(
                request, best, order_ids, state.get("facts")
            ),
            "action_steps": _action_steps(
                request, best, order_ids, state.get("facts")
            ),
            "internal_checks": missing_facts,
        }
        callback = state.get("on_partial")
        if callback:
            await callback(partial)
        return {}

    async def _generate_draft(self, state: AgentState) -> dict[str, Any]:
        request = state["request"]
        best = state.get("best")
        generation_candidates = state.get("generation_candidates", [])
        image_data_urls = state.get("image_data_urls", [])

        reply_draft = _clean_reply(best.content if best and best.kind in _REPLY_KINDS else None)
        reply_drafts = _local_reply_variants(reply_draft, request.reply_count) if reply_draft else []
        generation_status = "local_grounded"
        model_name: str | None = None
        streamed_text = ""
        fallback_signals: list[OperatorSignal] = []
        has_agent_reply = any(
            item.actor_type in {"agent", "operator", "customer_service"} and item.text.strip()
            for item in (request.history or [])
        )

        if generation_candidates or image_data_urls or has_agent_reply:
            llm_config = LLMService(self.store).config()
            legacy_enabled = llm_config.enabled and llm_config.provider != "none"
            multi_endpoints_enabled = bool(self.store.list_llm_endpoints(enabled_only=True))
            if multi_endpoints_enabled or legacy_enabled:
                try:
                    await self._stage(state, "开始生成客服可读草稿")
                    system, user = self._build_prompt(state)
                    gateway = self.llm_gateway
                    on_token = state.get("on_token")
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
                    await self._stage(state, "客服草稿生成完成")
                except Exception as exc:  # noqa: BLE001 - retain deterministic fallback
                    fallback_signals.append(
                        OperatorSignal(
                            kind="report",
                            code="LLM_FALLBACK",
                            severity="warning",
                            message="模型端点暂不可用，已回退到本地草稿。",
                        )
                    )
                    log_event(
                        LOGGER,
                        logging.WARNING,
                        "agent.graph.llm_fallback",
                        error_type=type(exc).__name__,
                    )

        if not reply_draft:
            reply_draft = _clarifying_reply(request, state.get("order_ids", []))
        if not reply_drafts:
            reply_drafts = _local_reply_variants(reply_draft, request.reply_count)
        on_token = state.get("on_token")
        if on_token and not streamed_text and reply_draft:
            for index in range(0, len(reply_draft), 12):
                await on_token(reply_draft[index : index + 12])

        return {
            "signals": list(state.get("signals", [])) + fallback_signals,
            "reply_draft": reply_draft,
            "reply_drafts": reply_drafts,
            "generation_status": generation_status,
            "model_name": model_name,
            "streamed_text": streamed_text,
        }

    def _build_prompt(self, state: AgentState) -> tuple[str, str | list[dict[str, Any]]]:
        # Import late to keep the graph module independent from prompt formatting
        # details and avoid enlarging the public service surface.
        from cs_agent.llm.legacy import decision_prompt

        request = state["request"]
        conversation = state.get("conversation", {})
        generation_candidates = state.get("generation_candidates", [])
        image_data_urls = state.get("image_data_urls", [])
        order_ids = state.get("order_ids", [])
        conversation_product_ids = [str(item) for item in (conversation.get("product_ids") or [])]
        product_ids = list(dict.fromkeys([*request.product_ids, *conversation_product_ids]))
        pre_cautions = _reply_cautions(
            state.get("primary", []),
            order_ids,
            state.get("has_attachment", False),
            _topic(request.message, state.get("best")),
            None,
        )
        missing_facts = list(state.get("missing_facts", []))
        if state.get("image_unavailable"):
            missing_facts.append("客户图片未能加载，不能推断图片内容，请人工查看原图。")
        return decision_prompt(
            request.message,
            knowledge_evidence(generation_candidates),
            conversation,
            request.reply_count,
            image_data_urls,
            history=[item.model_dump() for item in request.history],
            tool_results=state.get("tool_results", []),
            order_ids=order_ids,
            product_ids=product_ids,
            missing_facts=missing_facts,
            risk_flags=sorted(state.get("risk_flags", set())),
            reply_cautions=pre_cautions,
            attachment_count=len(request.attachment_ids),
            history_summary=request.history_summary,
        )

    async def _finalize(self, state: AgentState) -> dict[str, Any]:
        request = state["request"]
        candidates = state.get("candidates", [])
        primary = state.get("primary", [])
        best = state.get("best")
        conversation = state.get("conversation", {})
        order_ids = state.get("order_ids", [])
        has_attachment = state.get("has_attachment", False)
        reply_draft = state.get("reply_draft")
        reply_drafts = state.get("reply_drafts", [])
        signals = list(state.get("signals", []))
        missing_facts = list(state.get("missing_facts", []))
        if state.get("image_unavailable"):
            missing_facts.append("客户图片未能加载，不能推断图片内容，请人工查看原图。")

        if state.get("amount_candidate") and reply_draft and "补偿" in reply_draft:
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="MANUAL_AMOUNT_REQUIRED",
                    severity="warning",
                    message="如果方案涉及补偿，请填写已授权的实际金额。",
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

        topic = _topic(request.message, best)
        context_revision = (
            request.context_revision
            if request.context_revision is not None
            else int(conversation.get("context_revision", 0))
        )
        if not candidates:
            cautions = _reply_cautions([], order_ids, has_attachment, topic, reply_draft)
            if state.get("image_unavailable"):
                cautions.append("图片未能加载，请人工核对原图后再发送。")
            result = DecisionResponse(
                decision="ask",
                reply_draft=reply_draft,
                reply_drafts=reply_drafts,
                recommended_action=_recommended_action(
                    request, None, order_ids, state.get("facts")
                ),
                action_steps=_action_steps(request, None, order_ids, state.get("facts")),
                reply_cautions=cautions,
                evidence_ids=[],
                missing_facts=missing_facts,
                risk_flags=["no_evidence"],
                operator_signals=signals,
                knowledge_snapshot="sqlite-local",
                context_revision=context_revision,
                model_name=state.get("model_name"),
                generation_status=state.get("generation_status", "local_grounded"),
                tool_results=state.get("tool_results", []),
            )
            return {"result": result}

        reply_cautions = _reply_cautions(primary, order_ids, has_attachment, topic, reply_draft)
        if state.get("image_unavailable"):
            reply_cautions.append("图片未能加载，请人工核对原图后再发送。")
        risk_flags = state.get("risk_flags", set())
        output_risks = sorted(
            flag
            for flag in risk_flags
            if flag != "requires_verified_slot"
            or any("占位" in caution or "真实物流" in caution for caution in reply_cautions)
        )
        result = DecisionResponse(
            decision="present" if reply_draft and not missing_facts else "ask",
            reply_draft=reply_draft,
            reply_drafts=reply_drafts,
            recommended_action=_recommended_action(
                request, best, order_ids, state.get("facts")
            ),
            action_steps=_action_steps(request, best, order_ids, state.get("facts")),
            reply_cautions=reply_cautions,
            evidence_ids=[unit.knowledge_id for unit in candidates],
            missing_facts=missing_facts,
            risk_flags=output_risks,
            operator_signals=signals,
            knowledge_snapshot="sqlite-local",
            context_revision=context_revision,
            model_name=state.get("model_name"),
            generation_status=state.get("generation_status", "local_grounded"),
            tool_results=state.get("tool_results", []),
        )
        return {"result": result}


def create_decision_service(store: SQLiteStore) -> DecisionRuntime:
    """Create the configured decision runtime.

    ``CS_AGENT_AGENT_RUNTIME=langgraph`` (default) uses the LangGraph state
    machine. ``react`` enables the autonomous, tool-calling ReAct loop.
    ``legacy`` keeps the previous single-pass implementation available
    for rollback and A/B comparison.
    """

    runtime_name = os.getenv("CS_AGENT_AGENT_RUNTIME", "langgraph").strip().lower()
    if runtime_name == "legacy":
        return DecisionService(store)
    if runtime_name in {"", "langgraph", "graph"}:
        return LangGraphDecisionService(store)
    if runtime_name == "react":
        from cs_agent.decision.react import ReactDecisionService

        return ReactDecisionService(store)
    raise ValueError(f"unknown agent runtime: {runtime_name}")
