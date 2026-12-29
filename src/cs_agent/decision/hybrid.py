"""Unified hybrid customer-service decision runtime.

Single production pipeline (no LangGraph / ReAct / legacy runtime forks):

1. Context + deterministic SOP state machine (scenario intent, ladder step,
   amount band, return-unlock gate, always-on global guardrails).
2. Controlled information-gathering tool calls (native OpenAI/Ollama tool_calls
   with strict JSON-action fallback, validated arguments, bounded rounds/calls,
   multimodal image blocks preserved, real ``args`` passthrough).
3. Dedicated customer-copy generation (prompt completely separate from tool
   protocol, always-on style + SOP directive + typed templates + local rules +
   facts + history, real streaming via gateway) or clean local template fallback.
4. Deterministic output guardrails (blacklist replacement, early-return
   suppression, meta/internal instruction leak removal, unverified action and
   residual slot signals) + negotiation state persistence.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import logging
import re
from collections.abc import Awaitable, Callable
from typing import Any, Protocol

from cs_agent.core.logging import log_event
from cs_agent.decision.context import (
    context_budget_chars,
    fact_consistency_issues,
    fit_prompt_context,
    has_order_intent,
    retrieval_query,
    sanitize_history,
    selected_facts,
    session_context,
)
from cs_agent.decision.drafting import (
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
from cs_agent.decision.sop import SOPDirective, build_sop_directive
from cs_agent.decision.tools import AgentToolRegistry, ToolContext, ToolResult, default_tool_registry
from cs_agent.knowledge.intents import detect_intents
from cs_agent.knowledge.retrieval import retrieve, retrieve_by_intent, select_always_on
from cs_agent.llm.gateway import LLMGateway, NoLLMEndpointAvailable
from cs_agent.llm.legacy import LLMService
from cs_agent.schemas import (
    DecisionRequest,
    DecisionResponse,
    KnowledgeUnit,
    OperatorSignal,
)
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)

StageCallback = Callable[[str], Awaitable[None]]
TokenCallback = Callable[[str], Awaitable[None]]
PartialCallback = Callable[[dict[str, object]], Awaitable[None]]

_MAX_TOOL_ROUNDS = 2
_MAX_TOOL_CALLS = 6
_TOOL_PHASE_BUDGET_SECONDS = 10.0
_MAX_KNOWLEDGE_TOOL_ITEMS = 4

# Customer-safe local fallback phrases used ONLY when no published template
# matches the scenario. Never contain internal instructions or hardcoded amounts.
_SAFE_FALLBACK_BY_INTENT: dict[str, str] = {
    "product_identity": "亲亲 我们主营实木床、床垫和床头柜等家具，发货地南康，家装物流送装一体。您想了解哪款细节呢？🙏",
    "logistics_delay": "亲亲 家具是大件走家装物流，要多站中转送装。我这边先帮您核实当前真实物流节点，核实后第一时间同步给您🙏",
    "damage_minor": "亲亲 非常抱歉给您添麻烦了🙏 方便拍一张能看清划痕位置的照片吗？我们核实后给您安排修复和补偿方案。",
    "damage_severe": "亲亲 非常抱歉给您带来不好的体验🙏 麻烦您拍一下破损位置和整体的照片，我们核实后尽快给您处理方案。",
    "material_dispute": "亲亲 您的顾虑我理解了，非常抱歉让您有不好的感受。我先核对一下这款商品的工艺说明和订单信息，再给您明确答复。",
    "natural_traits": "亲亲 您的反馈我收到了🙏 我先帮您核实具体情况，稍后给您说明和安抚方案。",
    "shipping_fee": "亲亲 麻烦您发一下详细收货地址，我这边核算好运费和送装费用（含不含上楼、是否超区会分开跟您说清楚）再回复您哈。",
    "emotion_complaint": "亲亲 非常理解您着急的心情🙏 您反馈的问题我们重视，我先帮您核实处理，给您一个稳妥的说法。",
    "missing_parts": "亲亲 抱歉给您添麻烦了🙏 麻烦您说下具体缺了哪个配件、大概数量，我们核对后给您安排处理。",
    "product_function": "亲亲 您方便说一下具体是哪个接口或功能吗？最好有商品铭牌或床头位置的照片，我核实说明后教您操作哈。",
    "product_structure": "亲亲 感谢您的反馈，我先核对一下这款床的内部结构说明，核实后给您准确解释哈。",
    "return_refund": "亲亲 您的诉求我了解了。我先核对一下订单状态和当前处理进度，按平台规则为您确认后续办理方式。",
    "compensation_negotiation": "亲亲 理解您的想法，我这边帮您再申请争取一下，具体能申请到的额度确认后马上回复您，您看可以吗🙏",
}

_PROACTIVE_RETURN_PATTERNS = (
    "退货方案", "办理退货", "安排退货", "给您退货", "帮您退货", "给你退货",
    "协商退货", "申请退货", "给您退款", "帮您退款", "给你退款", "给您退",
    "帮您退", "再提退货", "提退货", "走退货", "退货处理", "退款退货",
)

_INTERNAL_LEAK_MARKERS = (
    "内部给AI", "不要原样发给客户", "给AI的执行指引", "【全局回复风格",
    "话术金额必须写", "补偿谈判阶段", "【本轮SOP", "SOPDirective", "全局回复风格：",
)

_UNVERIFIED_ACTION_PATTERNS = (
    "已经帮您申请到", "已经给您补发", "已经安排补发", "已联系物流", "已经退款",
    "已经发货", "已为您退款", "补偿已到账", "运费已退",
)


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


def _parse_json_action(text: str) -> dict[str, Any] | None:
    """Strictly parse a JSON tool action from model output; never accept prose."""

    raw = (text or "").strip()
    if not raw:
        return None
    raw = re.sub(r"^```(?:json)?\s*", "", raw, flags=re.I)
    raw = re.sub(r"\s*```$", "", raw).strip()
    candidates = [raw]
    match = re.search(r"\{.*\}", raw, re.S)
    if match and match.group(0) != raw:
        candidates.insert(0, match.group(0))
    for candidate in candidates:
        try:
            data = json.loads(candidate)
        except ValueError:
            continue
        if isinstance(data, dict):
            action = data.get("action")
            if action in {"done", "finish", "final_reply"}:
                return {"action": "done"}
            if action in {"call_tool", "tool"} and isinstance(data.get("tool") or data.get("name"), str):
                args = data.get("args") if isinstance(data.get("args"), dict) else data.get("arguments")
                return {
                    "action": "call_tool",
                    "tool": str(data.get("tool") or data.get("name")),
                    "args": args if isinstance(args, dict) else {},
                }
    return None


def _user_content_block(text: str, image_data_urls: list[str]) -> str | list[dict[str, Any]]:
    if image_data_urls:
        return [
            {"type": "text", "text": text},
            *({"type": "image_url", "image_url": {"url": url}} for url in image_data_urls),
        ]
    return text


def _short_text(value: Any, limit: int) -> str:
    text = str(value or "").strip()
    return text if len(text) <= limit else text[:limit] + "…"


class HybridDecisionService:
    """The single hybrid decision service: SOP state machine + tools + LLM copy."""

    def __init__(
        self,
        store: SQLiteStore,
        *,
        tool_registry: AgentToolRegistry | None = None,
        llm_gateway: LLMGateway | None = None,
        max_tool_rounds: int = _MAX_TOOL_ROUNDS,
        max_tool_calls: int = _MAX_TOOL_CALLS,
    ) -> None:
        self.store = store
        self.tool_registry = tool_registry or default_tool_registry()
        self._gateway_injected = llm_gateway is not None
        self.llm_gateway = llm_gateway or LLMGateway.for_store(store)
        self.max_tool_rounds = max(0, max_tool_rounds)
        self.max_tool_calls = max(0, max_tool_calls)

    @staticmethod
    def graph_definition() -> dict[str, Any]:
        """Return pipeline structure for diagnostics (kept under /v1/agent/graph)."""

        return {
            "entry": "load_context",
            "architecture": "sop_state_machine+controlled_tools+llm_copy+guardrails",
            "nodes": [
                {"name": "load_context", "purpose": "读取会话、收敛相关订单、白名单事实与图片"},
                {"name": "negotiation_sop", "purpose": "确定性补偿阶梯与退货解锁状态机"},
                {"name": "retrieve_knowledge", "purpose": "全局常驻规则 + 局部场景规则与话术检索"},
                {"name": "collect_tools", "purpose": "受控工具调用收集信息（原生 tools / JSON 回退）"},
                {"name": "generate_copy", "purpose": "独立文案生成阶段（支持多版本与真流式）"},
                {"name": "output_guardrails", "purpose": "黑名单、提前退货、内部指令与槽位硬护栏"},
            ],
            "edges": [
                ["load_context", "negotiation_sop"],
                ["negotiation_sop", "retrieve_knowledge"],
                ["retrieve_knowledge", "collect_tools"],
                ["collect_tools", "generate_copy"],
                ["generate_copy", "output_guardrails"],
                ["output_guardrails", "__end__"],
            ],
            "conditional_edges": [
                {
                    "source": "collect_tools",
                    "true": "collect_tools",
                    "false": "generate_copy",
                    "condition": "模型请求调用工具且未超工具轮次/次数/时间预算",
                }
            ],
        }

    # ------------------------------------------------------------------
    # Persistence helpers
    # ------------------------------------------------------------------

    def _session_id(self, request: DecisionRequest) -> str | None:
        try:
            row = self.store.get_session_by_identity(
                request.platform,
                request.shop_id,
                request.account_id or "",
                request.conversation_id,
            )
            if row and row.get("session_id"):
                return str(row["session_id"])
        except Exception:  # noqa: BLE001 - persistence lookup is best-effort
            pass
        return None

    # ------------------------------------------------------------------
    # Context, retrieval, template selection
    # ------------------------------------------------------------------

    def _contextual_candidates(
        self, query: str, units: list[KnowledgeUnit], directive: SOPDirective
    ) -> list[KnowledgeUnit]:
        candidates = retrieve(
            query,
            units,
            limit=10,
            intent=directive.intent if directive.intent != "general" else directive.scenario_intent,
        )
        # Guarantee the current scenario's rule & offer template are considered
        # alongside BM25 hits (local rules bind by intent, not text luck).
        targeted_intents = [directive.scenario_intent or directive.intent]
        targeted_intents.extend(directive.secondary_intents[:1])
        extra: list[KnowledgeUnit] = []
        for intent in targeted_intents:
            if not intent or intent == "general":
                continue
            extra.extend(retrieve_by_intent(units, intent, kind="rule", limit=1))
            extra.extend(retrieve_by_intent(units, intent, kind="template", limit=3))
        # Merge preserving relevance order, boosting scenario rule first.
        merged: list[KnowledgeUnit] = []
        seen: set[str] = set()
        for unit in [*extra[:4], *candidates, *extra]:
            if unit.knowledge_id in seen:
                continue
            seen.add(unit.knowledge_id)
            merged.append(unit)
        # Keep candidate list bounded and informative (templates + rules + facts).
        primary_list = [u for u in merged if u.kind in {"rule", "template", "fact", "policy"}][:8]
        return primary_list or merged[:6]

    def _pick_local_template(
        self,
        content_pools: list[KnowledgeUnit],
        directive: SOPDirective,
        query: str,
        *,
        allow_return: bool = False,
    ) -> str:
        """Deterministic customer-safe local fallback using clean templates only."""

        published_templates = [
            u for u in content_pools
            if u.kind == "template"
            and u.status == "published"
            and u.application_mode == "contextual"
            and not u.params.get("requires_return_unlock")
            and "{" not in u.content
        ]

        if (allow_return or directive.return_unlocked) and directive.return_unlocked and directive.step == 4:
            returns = [u for u in content_pools if u.params.get("requires_return_unlock") and u.status == "published"]
            if returns:
                return returns[0].content
        is_comp_push = directive.customer_rejected_offer or directive.intent == "compensation_negotiation"
        if is_comp_push and directive.scenario_intent in {
            "damage_minor", "damage_severe", "material_dispute", "natural_traits",
            "emotion_complaint", "missing_parts", "compensation_negotiation",
        }:
            want_step = min(max(directive.step, 1), 3)
            step_matches = [
                u for u in published_templates
                if u.intent == "compensation_negotiation"
                and int(u.params.get("step") or 0) == want_step
            ]
            if step_matches:
                return step_matches[0].content

        scenario = directive.scenario_intent or directive.intent
        target_intents = {scenario}
        if directive.intent != "general" and not is_comp_push:
            target_intents.add(directive.intent)
        pool = [u for u in published_templates if u.intent in target_intents and u.params.get("role") != "science"]
        if not pool:
            return _SAFE_FALLBACK_BY_INTENT.get(scenario, _SAFE_FALLBACK_BY_INTENT["compensation_negotiation"])

        def rank(unit: KnowledgeUnit) -> tuple[float, int, int]:
            score = float(unit.priority)
            if unit.layer != "builtin_fallback":
                score += 25.0  # shop-published templates outrank builtin fallback
            min_step = int(unit.params.get("min_step") or 0)
            if min_step and directive.step >= min_step and (directive.customer_rejected_offer or directive.at_ceiling):
                score += 8.0
            elif min_step and directive.step < min_step:
                score -= 20.0
            variant = unit.params.get("variant")
            if scenario == "logistics_delay":
                if any(k in query for k in ("哪个城市", "到哪里中转", "目前到哪")) and variant == "in_transit":
                    score += 15.0
                elif any(k in query for k in ("催", "这么久", "快点", "还没", "太慢", "超期", "还不发")) and variant == "urge":
                    score += 12.0
                elif variant == "standard":
                    score += 6.0
            elif scenario == "natural_traits":
                if any(k in query for k in ("味道", "气味", "甲醛", "环保", "散味")) and variant == "odor" or any(k in query for k in ("结疤", "色差", "纹理")) and variant == "knot_color":
                    score += 20.0
            elif scenario == "shipping_fee":
                if any(k in query for k in ("村镇", "超区", "农村", "搬楼")) and variant == "remote_area":
                    score += 20.0
                elif variant == "quote":
                    score += 6.0
            return (score, unit.priority, unit.version)

        pool.sort(key=rank, reverse=True)
        return pool[0].content

    # ------------------------------------------------------------------
    # Controlled tool collection phase (Stage 2)
    # ------------------------------------------------------------------

    async def _knowledge_lookup(
        self, request: DecisionRequest, args: dict[str, Any], product_ids: list[str]
    ) -> ToolResult:

        query = str(args.get("query") or request.message or "")[:300]
        units = self.store.list_knowledge(
            tenant_id=request.tenant_id,
            status="published",
            shop_id=request.shop_id,
            product_ids=product_ids,
        )
        hits = retrieve(query, units, limit=_MAX_KNOWLEDGE_TOOL_ITEMS)
        return ToolResult(
            tool="knowledge_lookup",
            status="ok" if hits else "skipped",
            data={
                "items": [
                    {
                        "title": u.title,
                        "kind": u.kind,
                        "intent": u.intent,
                        "content": _short_text(u.content, 300),
                        "constraints": u.constraints[:3],
                        "template_mode": u.template_mode,
                    }
                    for u in hits
                ]
            },
            message=None if hits else "未检索到匹配知识",
        )

    def _tool_context(
        self,
        request: DecisionRequest,
        conversation: dict[str, Any],
        order_ids: list[str],
        product_ids: list[str],
        candidates: list[KnowledgeUnit],
        image_data_urls: list[str],
    ) -> ToolContext:
        return ToolContext(
            request=request,
            store=self.store,
            conversation=conversation,
            order_ids=order_ids,
            product_ids=product_ids,
            candidates=candidates,
            image_data_urls=image_data_urls,
        )

    async def _execute_named_tool(
        self, name: str, args: dict[str, Any], tool_ctx: ToolContext, product_ids: list[str]
    ) -> ToolResult:
        if name == "knowledge_lookup":
            query = str(args.get("query") or "")[:300]
            if not query:
                return ToolResult(tool=name, status="error", message="参数 query 不能为空")
            return await self._knowledge_lookup(tool_ctx.request, args, product_ids)
        return await self.tool_registry.execute_one(tool_ctx, name, args)

    async def _collect_tools(
        self,
        request: DecisionRequest,
        tool_ctx: ToolContext,
        product_ids: list[str],
        base_context_payload: dict[str, Any],
        image_data_urls: list[str],
        llm_available: bool,
    ) -> tuple[list[dict[str, Any]], list[OperatorSignal]]:
        """Collect tool evidence with bounded native-tools or JSON-fallback loop."""

        selected_tools = self.tool_registry.select(tool_ctx)
        relevant_tools = list(selected_tools)
        # Offer on-demand knowledge search only when initial retrieval is thin.
        include_knowledge_tool = not tool_ctx.candidates
        tool_names = [t.name for t in relevant_tools] + (["knowledge_lookup"] if include_knowledge_tool else [])
        if not tool_names:
            return [], []

        signals: list[OperatorSignal] = []
        collected: list[Any] = []
        seen_calls: set[str] = set()

        if (
            llm_available
            and not include_knowledge_tool
            and relevant_tools
            and all(getattr(tool, "prefetch", False) for tool in relevant_tools)
        ):
            results = await self.tool_registry.execute(
                tool_ctx, names=[t.name for t in relevant_tools][: self.max_tool_calls]
            )
            return [r.as_dict() for r in results], signals

        if not llm_available:
            # Offline deterministic pre-selection so read-only snapshots remain
            # available in local_grounded mode.
            results = await self.tool_registry.execute(
                tool_ctx, names=[t.name for t in relevant_tools][: self.max_tool_calls]
            )
            return [r.as_dict() for r in results], signals

        tool_specs = self.tool_registry.openai_tools(tool_ctx)
        if include_knowledge_tool:
            tool_specs.append({
                "type": "function",
                "function": {
                    "name": "knowledge_lookup",
                    "description": "按关键词补充检索已发布的店铺售后知识与话术模板。",
                    "parameters": {
                        "type": "object",
                        "properties": {"query": {"type": "string", "maxLength": 200}},
                        "required": ["query"],
                        "additionalProperties": False,
                    },
                },
            })
        allowed_names = {spec["function"]["name"] for spec in tool_specs}

        tool_system_native = (
            "你是售后客服的上下文检索助手，只负责在写回复前调用工具补齐必要信息。"
            "不要撰写给客户的回复文案。信息足够时直接简短回复 DONE（不调用工具）。"
            "参数必须严格符合 JSON Schema；只能查询当前会话相关的事实与知识。"
        )
        tool_system_json = (
            "你是售后客服的上下文检索助手，只负责在写回复前调用工具补齐必要信息。\n"
            "每轮只能输出一个严格 JSON 对象（不要 Markdown、不要解释）：\n"
            '- 需要调用工具：{"action":"call_tool","tool":"工具名","args":{...}}\n'
            '- 信息已足够无需再调：{"action":"done"}\n'
            "可用工具说明：" + json.dumps(tool_specs, ensure_ascii=False) + "\n"
            "严禁把给客户的回复话术写进 JSON。"
        )

        context_text = json.dumps(
            {"当前客户消息": request.message, "已知上下文": base_context_payload},
            ensure_ascii=False,
        )[:12000]
        messages: list[dict[str, Any]] = [{"role": "user", "content": _user_content_block(context_text, image_data_urls)}]

        loop = asyncio.get_running_loop()
        deadline = loop.time() + _TOOL_PHASE_BUDGET_SECONDS
        use_native = True
        json_retry_budget = 2
        total_calls = 0

        for round_index in range(self.max_tool_rounds):
            if total_calls >= self.max_tool_calls or loop.time() >= deadline:
                break
            remaining_budget = max(0.5, min(deadline - loop.time(), 6.0))
            try:
                if use_native:
                    response = await asyncio.wait_for(
                        self.llm_gateway.complete_turn(
                            system=tool_system_native,
                            messages=messages,
                            tools=tool_specs,
                            capability="decision",
                            purpose="tool_turn",
                        ),
                        timeout=remaining_budget,
                    )
                    if not response.get("native_tools", True):
                        use_native = False
                else:
                    raise NoLLMEndpointAvailable("json_mode_forced")
            except Exception as exc:  # noqa: BLE001 - fall back to JSON action protocol
                # Native tools unsupported / failed on endpoints: fall back to
                # strict JSON action protocol via the shared completion entry.
                use_native = False
                if not isinstance(exc, (NoLLMEndpointAvailable, TimeoutError)):
                    log_event(
                        LOGGER,
                        logging.INFO,
                        "decision.hybrid.native_tools_fallback",
                        error_type=type(exc).__name__,
                    )
                try:
                    text = await asyncio.wait_for(
                        self.llm_gateway.complete_with_legacy_fallback(
                            system=tool_system_json,
                            user=context_text if not messages else json.dumps(
                                {"已知上下文": context_text[:6000], "工具结果": [c.as_dict() for c in collected][-4:]},
                                ensure_ascii=False,
                            )[:8000],
                            capability="decision",
                            purpose="tool_turn_json",
                        ),
                        timeout=remaining_budget,
                    )
                except Exception:  # noqa: BLE001 - tool phase is best-effort
                    break
                action = _parse_json_action(text)
                if action is None:
                    json_retry_budget -= 1
                    if json_retry_budget < 0:
                        break
                    continue
                if action["action"] == "done":
                    break
                name = str(action["tool"])
                args = action.get("args") if isinstance(action.get("args"), dict) else {}
                if name not in allowed_names or total_calls >= self.max_tool_calls:
                    messages.append({"role": "assistant", "content": json.dumps(action, ensure_ascii=False)})
                    messages.append({
                        "role": "user",
                        "content": f"工具 {name} 不在允许列表中或已达调用上限，请换用允许的工具或输出 {{\"action\":\"done\"}}。",
                    })
                    continue
                signature = f"{name}:{json.dumps(args, sort_keys=True, ensure_ascii=False)}"
                if signature in seen_calls:
                    break
                seen_calls.add(signature)
                result = await self._execute_named_tool(name, args, tool_ctx, product_ids)
                collected.append(result)
                total_calls += 1
                messages.append({"role": "assistant", "content": json.dumps(action, ensure_ascii=False)})
                messages.append({
                    "role": "user",
                    "content": "工具返回结果：" + json.dumps(result.as_dict(), ensure_ascii=False)[:2000]
                    + "。若信息已足够请输出 {\"action\":\"done\"}，否则继续输出下一个 call_tool JSON。",
                })
                continue

            # Native tool_calls response handling.
            if not response.get("tool_calls"):
                break
            messages.append(response["wire_message"])
            for tc in response["tool_calls"][: max(0, self.max_tool_calls - total_calls)]:
                name = str((tc.get("function") or {}).get("name") or "")
                raw_args = (tc.get("function") or {}).get("arguments")
                if isinstance(raw_args, str):
                    try:
                        args = json.loads(raw_args) if raw_args.strip() else {}
                    except ValueError:
                        args = {}
                elif isinstance(raw_args, dict):
                    args = raw_args
                else:
                    args = {}
                if name not in allowed_names:
                    tool_payload = {"status": "error", "message": f"工具 {name} 未开放"}
                else:
                    signature = f"{name}:{json.dumps(args, sort_keys=True, ensure_ascii=False)}"
                    if signature in seen_calls:
                        tool_payload = {"status": "skipped", "message": "相同参数工具已查询过，勿重复调用"}
                    else:
                        seen_calls.add(signature)
                        result = await self._execute_named_tool(name, args, tool_ctx, product_ids)
                        collected.append(result)
                        total_calls += 1
                        tool_payload = result.as_dict()
                messages.append({
                    "role": "tool",
                    "tool_call_id": str(tc.get("id") or f"call_{round_index}"),
                    "content": json.dumps(tool_payload, ensure_ascii=False)[:2000],
                })
            if total_calls >= self.max_tool_calls:
                break
            # A model turn that emitted tool_calls gets at most max_tool_rounds follow-up.

        _ = signals
        return [r.as_dict() for r in collected], signals

    # ------------------------------------------------------------------
    # Stage 3 prompt (copywriting only — completely separate from tools)
    # ------------------------------------------------------------------

    def _build_copy_prompt(
        self,
        request: DecisionRequest,
        *,
        directive: SOPDirective,
        always_on: list[KnowledgeUnit],
        candidates: list[KnowledgeUnit],
        primary_templates: list[KnowledgeUnit],
        science_templates: list[KnowledgeUnit],
        rule_units: list[KnowledgeUnit],
        tool_results: list[dict[str, Any]],
        conversation: dict[str, Any],
        order_ids: list[str],
        product_ids: list[str],
        facts: list[dict[str, Any]],
        missing_facts: list[str],
        risk_flags: set[str],
        reply_cautions: list[str],
        image_data_urls: list[str],
    ) -> tuple[str, str | list[dict[str, Any]]]:
        style_lines: list[str] = []
        global_policies: list[str] = []
        global_bans: list[str] = []
        for unit in always_on:
            if unit.kind == "style_guide":
                style_lines.append(unit.content)
                style_lines.extend(unit.constraints[:4])
            elif unit.kind == "prohibition":
                global_bans.append(unit.content)
            else:
                global_policies.append(unit.content)

        sop_directives = list(directive.instructions)
        sop_directives.extend(_SAFE_DIRECTIVES_COMMON)
        missing = list(missing_facts)
        if request.attachment_ids and not image_data_urls:
            missing.append("客户图片未能加载，不能推断图片内容，请人工查看原图。")

        context: dict[str, Any] = {
            "客户最新消息": request.message,
            "历史摘要": (request.history_summary or "")[:2000],
            "近期对话": sanitize_history([item.model_dump() for item in request.history]),
            "订单与商品事实": session_context(conversation, order_ids=order_ids, product_ids=product_ids),
            "事实来源提示": fact_freshness_cautions(conversation),
            "工具查询结果": [
                {
                    "tool": item.get("tool"),
                    "status": item.get("status"),
                    "data": item.get("data"),
                    "message": item.get("message"),
                }
                for item in tool_results[:8]
            ],
            "本轮SOP确定性策略": {
                **directive.as_prompt_dict(),
                "执行指令": sop_directives,
            },
            "场景内部处理指引（给AI参考，禁止原样发给客户）": [
                {
                    "场景": u.title,
                    "内部策略": u.content.replace("场景处理策略（内部给AI的执行指引，不要原样发给客户）：", ""),
                    "注意事项": u.constraints[:4],
                }
                for u in rule_units[:5]
            ],
            "主话术模板（按模式使用）": [
                {
                    "用途": u.title,
                    "template_mode": u.template_mode,
                    "使用要求": (
                        "基本固定话术：保留原句式和语气，只保留 XX 占位或按已核实路线填槽位；不自行加退货句"
                        if u.template_mode in {"slot_fill", "verbatim"}
                        else "科普参考：结合客户情况改写前半句说明，再自然衔接到主方案"
                    ),
                    "文本": u.content,
                    "约束": u.constraints[:4],
                }
                for u in primary_templates[:4]
            ],
            "科普话术参考（可改写融入，保留事实边界）": [
                {"文本": u.content, "注意": u.constraints[:3]} for u in science_templates[:3]
            ],
            "全局回复风格": list(dict.fromkeys(style_lines))[:8],
            "全局政策与权限": list(dict.fromkeys(global_policies))[:6],
            "全局禁令（红线）": list(dict.fromkeys(global_bans))[:12],
            "风险与缺失事实": {
                "missing_facts": missing,
                "risk_flags": sorted(risk_flags),
                "reply_cautions": reply_cautions,
            },
            "回复数量": request.reply_count,
        }
        context = fit_prompt_context(context, context_budget_chars())
        json_text = json.dumps(context, ensure_ascii=False)

        system = (
            "你是电商售后客服的话术撰写助手，只负责撰写可以直接发给客户的中文聊天回复。\n"
            "输入中分清了全局规则、内部处理指引、话术模板、事实和禁令，请严格按以下规则撰写：\n"
            "1. 只输出客户能看懂的自然口语话术，绝不把内部处理指令（如“不争辩不硬杠”“先登记”“给AI参考”等）写给客户。\n"
            "2. 话术模板的使用必须服从其 template_mode：slot_fill 模式基本沿用模板原文句式，只处理 XX 槽位和已核实的真实路线节点；"
            "paraphrase 模式的科普话术可改写并自然融入；未列入模板的政策细节不要自行发挥。\n"
            "3. 金额严格按本轮 SOP 策略：需要保留槽位时统一写 XX元，绝不自行编造具体金额或承诺已到账、已打款。\n"
            "4. 只有客户自己主动要求退货或 SOP 明确允许退货兜底时才可提及退货；常规回复绝不主动抛出退货/退款。\n"
            "5. 严格遵守全局禁令与黑名单：绝对不说黑名单句子，不编造物流位置、发货状态或已执行的动作。\n"
            "6. 语气共情自然、简洁，遵守全局回复风格（默认空格断句、单条200字以内、可适当加🙏🥺😊表情）。\n"
            "7. 不要输出标题、Markdown、代码块、内部备注、处理要点或“回复草稿”等字样。"
            + (f"请生成 {request.reply_count} 个表达侧重点不同但事实、金额占位与处理边界一致的版本，用 [版本1]、[版本2] 等标记。" if request.reply_count > 1 else "")
            + ("图片已附上：先判断是聊天截图还是商品细节图；截图看不清商品细节时再请客户拍商品细节，不要索要聊天截图。" if image_data_urls else "")
        )
        user = _user_content_block(json_text, image_data_urls)
        return system, user

    # ------------------------------------------------------------------
    # Deterministic output guardrails (Stage 4)
    # ------------------------------------------------------------------

    def _apply_guardrails(
        self,
        drafts: list[str],
        *,
        directive: SOPDirective,
        fallback_text: str,
        customer_message: str,
        signals: list[OperatorSignal],
    ) -> list[str]:
        cleaned: list[str] = []
        guarded_flags = {"return_suppressed": False, "phrase_replaced": False, "meta_leak": False}
        for raw in drafts:
            value = _clean_reply(raw)
            if not value:
                continue
            value = re.sub(r"^\[版本\s*\d+\]\s*", "", value).strip()

            # 1. Internal/meta instruction leakage: replace with clean template.
            if any(marker in value for marker in _INTERNAL_LEAK_MARKERS):
                value = fallback_text
                guarded_flags["meta_leak"] = True

            # 2. Blacklisted phrases: deterministic replacement + ack signal.
            for phrase in directive.forbidden_phrases:
                if phrase and phrase in value:
                    replacement = directive.preferred_alternative or "按您当时选的款式给您安排"
                    value = value.replace(phrase, replacement)
                    guarded_flags["phrase_replaced"] = True

            # 3. Early proactive return suppression (never block customer-initiated return
            #    rights; only suppress unsolicited return offers before ceiling).
            if (
                not directive.return_unlocked
                and not directive.customer_asked_return
                and any(pattern in value for pattern in _PROACTIVE_RETURN_PATTERNS)
            ):
                value = fallback_text
                guarded_flags["return_suppressed"] = True
            # Also suppress return offers in pure emotion-complaint or parts contexts when
            # customer did not ask (shop SOP explicitly forbids return there).
            if (
                not directive.customer_asked_return
                and directive.scenario_intent in {"emotion_complaint", "missing_parts"}
                and any(p in value for p in ("退货方案", "给您退货", "办理退货", "协商退货"))
            ):
                value = fallback_text
                guarded_flags["return_suppressed"] = True

            if value and value not in cleaned:
                cleaned.append(value)

        if guarded_flags["phrase_replaced"]:
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="GUARDRAIL_PHRASE_REPLACED",
                    severity="warning",
                    message="草稿触发了黑名单禁用词，系统已替换为合规说法，请确认后再发送。",
                    requires_ack=True,
                )
            )
        if guarded_flags["return_suppressed"]:
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="GUARDRAIL_RETURN_SUPPRESSED",
                    severity="warning",
                    message="已拦截提前主动抛出退货的表述并替换为留客方案，请确认补偿策略后再发送。",
                    requires_ack=True,
                )
            )
        if guarded_flags["meta_leak"]:
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="GUARDRAIL_INTERNAL_LEAK_BLOCKED",
                    severity="warning",
                    message="草稿疑似混入内部规则说明，已自动替换为干净话术模板。",
                    requires_ack=True,
                )
            )
        return cleaned

    # ------------------------------------------------------------------
    # Main entry point
    # ------------------------------------------------------------------

    async def decide(
        self,
        request: DecisionRequest,
        *,
        on_stage: StageCallback | None = None,
        on_token: TokenCallback | None = None,
        on_partial: PartialCallback | None = None,
    ) -> DecisionResponse:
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
            order_ids = [str(item) for item in (request.order_ids or conversation.get("order_ids", []))]
        conversation_product_ids = [str(item) for item in (conversation.get("product_ids") or [])]
        product_ids = list(dict.fromkeys([*request.product_ids, *conversation_product_ids]))
        facts = selected_facts(conversation, order_ids)

        units = self.store.list_knowledge(
            tenant_id=request.tenant_id,
            status="published",
            shop_id=request.shop_id,
            product_ids=product_ids,
        )
        always_on = select_always_on(
            units, max_items=20, shop_id=request.shop_id, product_ids=product_ids
        )
        # Session prior negotiation state (pure SELECT).
        prior_state: dict[str, Any] = {}
        session_id = self._session_id(request)
        if session_id:
            prior_state = self.store.get_session_payload(session_id).get("negotiation_state") or {}

        intent_source = request.message if detect_intents(request.message) else retrieval_query(request.message, request.history, facts)
        # Structured parameter units feed ladder/bands into the SOP state machine
        # even when their parameter row is contextual (amount band reference row).
        sop_param_units = [u for u in units if u.kind == "parameter" and u.status == "published"]
        directive = build_sop_directive(
            intent_source or request.message, request.history, [*always_on, *sop_param_units], prior_state
        )
        query = retrieval_query(request.message, request.history, facts)
        candidates = self._contextual_candidates(query, units, directive)

        if on_stage:
            await on_stage("已读取会话上下文")
        if on_stage:
            await on_stage(f"已筛选 {len(candidates)} 条相关知识")

        log_event(
            LOGGER,
            logging.INFO,
            "decision.hybrid.context_loaded",
            conversation_id=request.conversation_id,
            intent=directive.scenario_intent,
            step=directive.step,
            candidate_count=len(candidates),
        )

        # Risk, missing facts, signals.
        signals: list[OperatorSignal] = []
        missing_facts: list[str] = []
        risk_flags: set[str] = set()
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

        # Primary units and templates (contextual only).
        primary_candidates = candidates[:5]
        for unit in primary_candidates:
            if unit.application_mode == "contextual":
                risk_flags.update(unit.risk_flags)
        amount_candidate = any(
            "补偿" in u.content or u.intent == "compensation_negotiation"
            for u in primary_candidates
            if u.kind in {"template", "rule", "parameter"}
        ) or directive.intent in {"compensation_negotiation"} or directive.scenario_intent in {"damage_minor", "damage_severe", "material_dispute"}

        # Load images early so vision is available to both tools and copywriter.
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
        if "high_risk_claim" in risk_flags:
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="KNOWLEDGE_REVIEW_REQUIRED",
                    severity="high",
                    message="命中的知识包含高风险表述（如材质/甲醛/实物一致性承诺），发送前需要人工复核。",
                    requires_ack=True,
                )
            )

        best_template = self._best_template_from(candidates, directive)
        reply_cautions = _reply_cautions(
            primary_candidates, order_ids, bool(request.attachment_ids), _topic(request.message, best_template), None
        )
        reply_cautions.extend(fact_freshness_cautions(conversation))
        if directive.return_unlocked and not directive.customer_asked_return:
            reply_cautions.append("已到补偿授权上限，本轮包含退货兜底方案，发送前请客服确认授权。")

        # Deterministic partial recommendation emitted before LLM calls.
        action_ref = best_template or (candidates[0] if candidates else None)
        if on_partial:
            await on_partial({
                "recommended_action": _recommended_action(request, action_ref, order_ids, facts),
                "action_steps": _action_steps(request, action_ref, order_ids, facts),
                "internal_checks": missing_facts,
            })

        # Local clean fallback draft (only clean customer templates).
        pool_for_fallback = [u for u in units if u.status == "published"] + candidates
        fallback_text = self._pick_local_template(pool_for_fallback, directive, query, allow_return=True)
        fallback_clean = _clean_reply(fallback_text) or _clarifying_reply(request, order_ids)

        # Stage 2: controlled tool collection.
        tool_ctx = self._tool_context(request, conversation, order_ids, product_ids, candidates, image_data_urls)
        llm_config = LLMService(self.store).config()
        legacy_enabled = llm_config.enabled and llm_config.provider != "none"
        multi_endpoints_enabled = bool(self.store.list_llm_endpoints(enabled_only=True))
        llm_available = bool(self._gateway_injected or multi_endpoints_enabled or legacy_enabled)

        base_context_payload = {
            "会话事实": session_context(conversation, order_ids=order_ids, product_ids=product_ids),
            "当前SOP": directive.as_prompt_dict(),
        }
        tool_results, tool_signals = await self._collect_tools(
            request, tool_ctx, product_ids, base_context_payload, image_data_urls, llm_available
        )
        signals.extend(tool_signals)
        if on_stage:
            await on_stage(f"受控工具收集完成：{len(tool_results)} 项结果")

        # Evidence roles for Stage 3.
        primary_templates, science_templates, rule_units = self._select_prompt_evidence(
            candidates, directive, units
        )

        reply_draft: str | None = None
        reply_drafts: list[str] = []
        generation_status = "local_grounded"
        model_name: str | None = None
        streamed_text = ""
        raw_drafts: list[str] = []

        if llm_available:
            system, user = self._build_copy_prompt(
                request,
                directive=directive,
                always_on=always_on,
                candidates=candidates,
                primary_templates=primary_templates,
                science_templates=science_templates,
                rule_units=rule_units,
                tool_results=tool_results,
                conversation=conversation,
                order_ids=order_ids,
                product_ids=product_ids,
                facts=facts,
                missing_facts=missing_facts,
                risk_flags=risk_flags,
                reply_cautions=list(dict.fromkeys(reply_cautions)),
                image_data_urls=image_data_urls,
            )
            try:
                if on_stage:
                    await on_stage("开始生成客服可读草稿")
                gateway = self.llm_gateway
                if on_token:
                    async for delta in gateway.stream_with_legacy_fallback(system=system, user=user):
                        streamed_text += delta
                        await on_token(delta)
                    raw_drafts = _split_replies(streamed_text, request.reply_count)
                else:
                    text = await gateway.complete_with_legacy_fallback(system=system, user=user)
                    raw_drafts = _split_replies(text, request.reply_count)
                if raw_drafts and on_stage:
                    await on_stage("客服草稿生成完成")
            except Exception as exc:  # noqa: BLE001 - deterministic clean fallback
                signals.append(
                    OperatorSignal(
                        kind="report",
                        code="LLM_FALLBACK",
                        severity="warning",
                        message="模型端点暂不可用，已回退到本地已审核话术模板草稿。",
                    )
                )
                log_event(
                    LOGGER,
                    logging.WARNING,
                    "decision.hybrid.llm_fallback",
                    error_type=type(exc).__name__,
                )
                raw_drafts = []

        local_variants = _local_reply_variants(fallback_clean, request.reply_count) if fallback_clean else []
        drafts = self._apply_guardrails(
            raw_drafts or local_variants,
            directive=directive,
            fallback_text=fallback_clean,
            customer_message=request.message,
            signals=signals,
        )
        if not drafts:
            drafts = [fallback_clean]
        drafts = drafts[: max(1, request.reply_count)]
        # Pad multi-version count using gentle greeting variants without changing facts.
        if request.reply_count > 1 and len(drafts) < request.reply_count:
            for candidate in _local_reply_variants(drafts[0], request.reply_count * 2):
                if candidate not in drafts and len(drafts) < request.reply_count:
                    # Still run guardrail so padded variants obey bans too.
                    guarded = self._apply_guardrails(
                        [candidate],
                        directive=directive,
                        fallback_text=fallback_clean,
                        customer_message=request.message,
                        signals=[],
                    )
                    if guarded and guarded[0] not in drafts:
                        drafts.append(guarded[0])

        reply_draft = drafts[0] if drafts else None
        reply_drafts = drafts
        if raw_drafts:
            generation_status = "llm_grounded"
            model_name = self.llm_gateway.last_model_name or llm_config.model

        # Guardrail-driven ack signals and slot/amount verification.
        all_drafts_text = "\n".join(drafts)
        if "XX元" in all_drafts_text or ("补偿" in all_drafts_text and amount_candidate):
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="MANUAL_AMOUNT_REQUIRED",
                    severity="warning",
                    message="话术包含补偿金额槽位 XX元，请填入当前 SOP 档位内已授权的真实金额后再发送。",
                    requires_ack=True,
                )
            )
        if any(token in all_drafts_text for token in ("XX市", "XX县", "XX路", "{", "{{")):
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="SLOT_FILL_REQUIRED",
                    severity="warning",
                    message="草稿仍含路线城市/县域或其他占位符，请按真实物流节点替换后发送（不提前透露精确中转城市）。",
                    requires_ack=True,
                )
            )
        if directive.forbid_amount_fabrication and re.search(r"\d+\s*元", all_drafts_text):
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="AMOUNT_NUMBER_REVIEW_REQUIRED",
                    severity="warning",
                    message="草稿中出现了具体数字金额（店铺规则要求由客服定金额），请核对是否为已授权金额。",
                    requires_ack=True,
                )
            )
        # Unexecuted action claims: never block a valid template outright, but require ack.
        has_unverified_claim = any(p in all_drafts_text for p in _UNVERIFIED_ACTION_PATTERNS) or (
            "action_evidence_required" in risk_flags
            and any(w in all_drafts_text for w in ("补发", "申请到", "联系物流"))
        )
        if has_unverified_claim:
            signals.append(
                OperatorSignal(
                    kind="present",
                    code="ACTION_EVIDENCE_REQUIRED",
                    severity="warning",
                    message="草稿涉及补发/申请/查询等已执行或已申请动作表述，请确认已实际办理或有凭证后再发送。",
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
        if on_token and not streamed_text and reply_draft:
            for index in range(0, len(reply_draft), 12):
                await on_token(reply_draft[index : index + 12])

        # Persist updated negotiation state for future turns (session payload).
        if session_id:
            with contextlib.suppress(Exception):
                self.store.merge_session_payload(session_id, {"negotiation_state": directive.state})

        context_revision = (
            request.context_revision
            if request.context_revision is not None
            else int(conversation.get("context_revision", 0))
        )
        final_cautions = _reply_cautions(
            primary_candidates, order_ids, bool(request.attachment_ids), _topic(request.message, best_template), reply_draft
        )
        final_cautions.extend(fact_freshness_cautions(conversation))
        if directive.return_unlocked and not directive.customer_asked_return:
            final_cautions.append("已到补偿授权上限，本轮包含退货兜底方案，发送前请客服确认授权。")
        if image_unavailable:
            final_cautions.append("图片未能加载，请人工核对原图后再发送。")
        if directive.forbid_amount_fabrication and re.search(r"\d+\s*元", all_drafts_text):
            final_cautions.append("店铺规则要求金额写 XX元 由客服填入，草稿含数字金额请人工核对。")
        final_cautions = list(dict.fromkeys(final_cautions))

        output_risks = sorted(
            flag
            for flag in risk_flags
            if flag != "requires_verified_slot"
            or ("XX" in all_drafts_text or any("占位" in c or "真实物流" in c for c in final_cautions))
        )
        if "XX" in all_drafts_text and "requires_verified_slot" not in output_risks:
            output_risks.append("requires_verified_slot")
            output_risks.sort()

        evidence_units: list[KnowledgeUnit] = []
        seen_ev: set[str] = set()
        for unit in [*primary_templates, *science_templates, *rule_units, *candidates]:
            if unit.application_mode != "contextual" or unit.knowledge_id in seen_ev:
                continue
            seen_ev.add(unit.knowledge_id)
            evidence_units.append(unit)

        snapshot_id = self.store.knowledge_snapshot_id(request.tenant_id)
        result = DecisionResponse(
            decision="present" if reply_draft and not missing_facts else "ask",
            reply_draft=reply_draft,
            reply_drafts=reply_drafts,
            recommended_action=_recommended_action(request, action_ref, order_ids, facts),
            action_steps=_action_steps(request, action_ref, order_ids, facts),
            reply_cautions=final_cautions,
            evidence_ids=[u.knowledge_id for u in (evidence_units or candidates)],
            missing_facts=list(dict.fromkeys(missing_facts)),
            risk_flags=output_risks if (candidates or image_data_urls) else ["no_evidence"],
            operator_signals=signals,
            knowledge_snapshot=snapshot_id,
            context_revision=context_revision,
            model_name=model_name,
            generation_status=generation_status,
            tool_results=tool_results,
        )
        return result

    # ------------------------------------------------------------------
    # Evidence role helpers
    # ------------------------------------------------------------------

    def _best_template_from(self, candidates: list[KnowledgeUnit], directive: SOPDirective) -> KnowledgeUnit | None:
        for unit in candidates:
            if unit.kind == "template" and unit.template_mode == "slot_fill" and unit.intent == directive.scenario_intent:
                return unit
        for unit in candidates:
            if unit.kind == "template":
                return unit
        return None

    def _select_prompt_evidence(
        self,
        candidates: list[KnowledgeUnit],
        directive: SOPDirective,
        all_units: list[KnowledgeUnit],
    ) -> tuple[list[KnowledgeUnit], list[KnowledgeUnit], list[KnowledgeUnit]]:
        scenario = directive.scenario_intent or directive.intent
        relevant_intents = {scenario, directive.intent}
        if directive.customer_asked_return:
            relevant_intents.add("return_refund")
        if directive.customer_rejected_offer or directive.intent == "compensation_negotiation":
            relevant_intents.add("compensation_negotiation")

        # Rules: scenario contextual rules for primary + top secondary intents.
        rule_units = [
            u for u in candidates
            if u.kind in {"rule", "policy", "fact"} and (u.intent in relevant_intents or u.intent == "general")
        ][:5]

        # Step-specific compensation template selection.
        offers: list[KnowledgeUnit] = []
        science: list[KnowledgeUnit] = []
        if directive.return_unlocked and not directive.customer_asked_return and directive.step == 4:
            returns = [
                u for u in all_units
                if u.kind == "template" and u.params.get("requires_return_unlock")
            ]
            offers.extend(returns[:1])
        elif directive.customer_rejected_offer or directive.intent == "compensation_negotiation":
            want_step = min(max(directive.step, 1), 3)
            step_units = [
                u for u in all_units
                if u.kind == "template" and u.intent == "compensation_negotiation"
                and int(u.params.get("step") or 0) == want_step
            ]
            offers.extend(step_units[:1])
        # Add scenario offer templates from candidates (and from pool if BM25 missed).
        pool_templates = [
            u for u in candidates
            if u.kind == "template"
            and u.params.get("role") != "science"
            and u.intent in relevant_intents
        ]
        pool_templates += [
            u for u in retrieve_by_intent(all_units, scenario, kind="template", limit=5)
            if u.params.get("role") != "science"
        ]
        seen_ids = {u.knowledge_id for u in offers}
        ordered_offers = sorted(
            pool_templates,
            key=lambda u: (
                1 if u.layer != "builtin_fallback" else 0,
                1 if int(u.params.get("min_step") or 0) <= directive.step else 0,
                1 if not (int(u.params.get("min_step") or 0) >= 3 and directive.step < 3) else 0,
                u.priority,
            ),
            reverse=True,
        )
        for unit in ordered_offers:
            if unit.knowledge_id in seen_ids or unit.params.get("requires_return_unlock"):
                continue
            min_step = int(unit.params.get("min_step") or 0)
            if min_step and min_step > directive.step and not directive.customer_asked_return:
                continue
            seen_ids.add(unit.knowledge_id)
            offers.append(unit)
            if len(offers) >= 3:
                break

        for unit in candidates:
            if (
                unit.kind == "template"
                and unit.intent in relevant_intents
                and (unit.params.get("role") == "science" or unit.template_mode == "paraphrase")
            ):
                science.append(unit)
        if not science and scenario in {"damage_minor", "material_dispute", "natural_traits"}:
            science = retrieve_by_intent(all_units, scenario, kind="template", limit=4)
            science = [u for u in science if u.params.get("role") == "science"][:2]
        return offers[:3], science[:3], rule_units


_SAFE_DIRECTIVES_COMMON = [
    "只输出给客户看的自然话术，不要解释你的思路或复述规则。",
    "事实与工具结果来自会话快照时，只引用已确认的信息，不把旧状态说成当前实时状态。",
]


def create_decision_service(store: SQLiteStore) -> DecisionRuntime:
    """Create the single unified hybrid decision runtime (no runtime forks)."""

    return HybridDecisionService(store)
