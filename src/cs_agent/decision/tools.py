"""Extensible, argument-aware tool layer for the hybrid customer-service agent.

Tools are read-oriented: they receive :class:`ToolContext` plus validated model
``args`` (when supplied), return structured :class:`ToolResult` objects, and
never mutate conversation state directly.
"""

from __future__ import annotations

import asyncio
import inspect
import json
import logging
import os
import re
import time
from abc import ABC, abstractmethod
from collections.abc import Awaitable, Callable, Iterable
from dataclasses import dataclass, field
from typing import Any, Literal
from urllib.parse import urlparse

import httpx

from cs_agent.core.logging import log_event
from cs_agent.decision.context import selected_facts
from cs_agent.schemas import DecisionRequest, KnowledgeUnit
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)

ToolStatus = Literal["ok", "skipped", "error"]


@dataclass(slots=True)
class ToolContext:
    """Immutable-ish input passed to every agent tool invocation."""

    request: DecisionRequest
    store: SQLiteStore
    conversation: dict[str, Any] = field(default_factory=dict)
    order_ids: list[str] = field(default_factory=list)
    product_ids: list[str] = field(default_factory=list)
    candidates: list[KnowledgeUnit] = field(default_factory=list)
    image_data_urls: list[str] = field(default_factory=list)

    @property
    def message(self) -> str:
        """Current customer message."""

        return self.request.message

    @property
    def attachment_ids(self) -> list[str]:
        """Attachment IDs for the current customer turn only."""

        return list(dict.fromkeys(self.request.attachment_ids))


@dataclass(slots=True)
class ToolResult:
    """Structured result returned by one tool."""

    tool: str
    status: ToolStatus = "ok"
    data: dict[str, Any] = field(default_factory=dict)
    message: str | None = None
    duration_ms: int = 0

    def as_dict(self) -> dict[str, Any]:
        """Return a JSON-safe representation for prompts, logs, and responses."""

        return {
            "tool": self.tool,
            "status": self.status,
            "data": self.data,
            "message": self.message,
            "duration_ms": self.duration_ms,
        }


def validate_tool_args(schema: dict[str, Any] | None, args: dict[str, Any]) -> list[str]:
    """Lightweight JSON Schema validator (object properties, types, required, enum).

    Returns a list of human-readable validation error strings (empty = valid).
    """

    if not isinstance(schema, dict):
        return []
    if not isinstance(args, dict):
        return ["arguments must be a JSON object"]
    errors: list[str] = []
    required = schema.get("required")
    if isinstance(required, list):
        for key in required:
            if key not in args or args[key] is None:
                errors.append(f"missing required argument: {key}")
    properties = schema.get("properties") if isinstance(schema.get("properties"), dict) else {}
    if schema.get("additionalProperties") is False:
        for key in args:
            if key not in properties:
                errors.append(f"unknown argument: {key}")
    for key, value in args.items():
        spec = properties.get(key)
        if not isinstance(spec, dict):
            continue
        expected_type = spec.get("type")
        if expected_type == "string" and not isinstance(value, str):
            errors.append(f"{key} must be a string")
        elif expected_type == "integer" and (not isinstance(value, int) or isinstance(value, bool)):
            errors.append(f"{key} must be an integer")
        elif expected_type == "number" and (not isinstance(value, (int, float)) or isinstance(value, bool)):
            errors.append(f"{key} must be a number")
        elif expected_type == "boolean" and not isinstance(value, bool):
            errors.append(f"{key} must be a boolean")
        elif expected_type == "array" and not isinstance(value, list):
            errors.append(f"{key} must be an array")
        if isinstance(spec.get("enum"), list) and value not in spec["enum"]:
            errors.append(f"{key} must be one of {spec['enum']}")
        if isinstance(value, str) and isinstance(spec.get("maxLength"), int) and len(value) > spec["maxLength"]:
            errors.append(f"{key} exceeds maxLength {spec['maxLength']}")
    return errors


def _accepts_args(func: Callable[..., Any]) -> bool:
    try:
        params = list(inspect.signature(func).parameters.values())
    except (TypeError, ValueError):
        return False
    return any(p.kind == inspect.Parameter.VAR_KEYWORD for p in params) or sum(
        1 for p in params if p.kind in (inspect.Parameter.POSITIONAL_ONLY, inspect.Parameter.POSITIONAL_OR_KEYWORD)
    ) >= 2


class AgentTool(ABC):
    """Base class for deterministic or remote agent tools."""

    name: str = "unnamed_tool"
    description: str = ""
    timeout_seconds: float = 5.0
    parameters: dict[str, Any] = {"type": "object", "properties": {}}
    prefetch: bool = False

    def should_run(self, context: ToolContext) -> bool:
        """Return whether this tool is relevant to the current decision."""

        return True

    @abstractmethod
    async def run(self, context: ToolContext, args: dict[str, Any] | None = None) -> ToolResult:
        """Execute the tool with optional validated arguments."""

        raise NotImplementedError

    def describe(self) -> dict[str, Any]:
        """Return metadata suitable for diagnostics and console display."""

        return {
            "name": self.name,
            "description": self.description,
            "timeout_seconds": self.timeout_seconds,
            "parameters": self.parameters,
        }

    def openai_spec(self) -> dict[str, Any]:
        """OpenAI/Ollama native function-calling tool schema."""

        return {
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.parameters,
            },
        }


ToolFunc = Callable[..., "ToolResult | dict[str, Any] | None | Awaitable[ToolResult | dict[str, Any] | None]"]
ToolPredicate = Callable[[ToolContext], bool]


class FunctionTool(AgentTool):
    """Adapt a sync or async Python function (with or without args) to a tool."""

    def __init__(
        self,
        *,
        name: str,
        description: str,
        func: ToolFunc,
        should_run: ToolPredicate | None = None,
        timeout_seconds: float = 5.0,
        parameters: dict[str, Any] | None = None,
        prefetch: bool = False,
    ) -> None:
        self.name = name
        self.description = description
        self.func = func
        self._should_run = should_run
        self.timeout_seconds = timeout_seconds
        self.parameters = parameters or {"type": "object", "properties": {}}
        self.prefetch = prefetch
        self._func_takes_args = _accepts_args(func)

    def should_run(self, context: ToolContext) -> bool:
        return True if self._should_run is None else bool(self._should_run(context))

    async def run(self, context: ToolContext, args: dict[str, Any] | None = None) -> ToolResult:
        value = self.func(context, args or {}) if self._func_takes_args else self.func(context)
        if inspect.isawaitable(value):
            value = await value
        if isinstance(value, ToolResult):
            return value
        if value is None:
            return ToolResult(tool=self.name, status="skipped", message="工具未返回数据")
        if not isinstance(value, dict):
            return ToolResult(tool=self.name, status="ok", data={"result": value})
        return ToolResult(tool=self.name, status="ok", data=value)


def _render_template(value: Any, context: ToolContext, args: dict[str, Any]) -> Any:
    if isinstance(value, str):
        def repl(match: re.Match[str]) -> str:
            path = match.group(1).strip()
            if path.startswith("args."):
                target: Any = args.get(path[5:])
            elif path == "message":
                target = context.message
            elif path == "order_ids":
                target = context.order_ids
            elif path == "product_ids":
                target = context.product_ids
            else:
                return match.group(0)
            return "" if target is None else (target if isinstance(target, str) else json.dumps(target, ensure_ascii=False))
        return re.sub(r"\{\{\s*([a-zA-Z0-9_.]+)\s*\}\}", repl, value)
    if isinstance(value, list):
        return [_render_template(item, context, args) for item in value]
    if isinstance(value, dict):
        return {key: _render_template(item, context, args) for key, item in value.items()}
    return value


class HttpAgentTool(AgentTool):
    """Adapter for a JSON HTTP tool endpoint configured by environment."""

    def __init__(
        self,
        *,
        name: str,
        description: str,
        endpoint: str,
        method: str = "POST",
        headers: dict[str, str] | None = None,
        timeout_seconds: float = 5.0,
        should_run: ToolPredicate | None = None,
        payload_builder: Callable[..., dict[str, Any]] | None = None,
        parameters: dict[str, Any] | None = None,
        payload_template: dict[str, Any] | None = None,
    ) -> None:
        self.name = name
        self.description = description
        self.endpoint = endpoint
        self.method = method.upper()
        self.headers = headers or {}
        self.timeout_seconds = timeout_seconds
        self._should_run = should_run
        self._payload_builder = payload_builder
        self.parameters = parameters or {"type": "object", "properties": {}}
        self.payload_template = payload_template
        self._builder_takes_args = _accepts_args(payload_builder) if payload_builder else False

    def should_run(self, context: ToolContext) -> bool:
        return True if self._should_run is None else bool(self._should_run(context))

    def build_payload(self, context: ToolContext, args: dict[str, Any] | None = None) -> dict[str, Any]:
        resolved_args = args or {}
        if self._payload_builder:
            if self._builder_takes_args:
                return self._payload_builder(context, resolved_args)
            return self._payload_builder(context)
        if self.payload_template is not None:
            return _render_template(self.payload_template, context, resolved_args)
        return {
            "tool": self.name,
            "message": context.message,
            "platform": context.request.platform,
            "shop_id": context.request.shop_id,
            "conversation_id": context.request.conversation_id,
            "order_ids": context.order_ids,
            "product_ids": context.product_ids,
            "attachment_ids": context.attachment_ids,
            "image_count": len(context.image_data_urls),
            "args": resolved_args,
        }

    async def run(self, context: ToolContext, args: dict[str, Any] | None = None) -> ToolResult:
        payload = self.build_payload(context, args)
        async with httpx.AsyncClient(timeout=self.timeout_seconds) as client:
            response = await client.request(self.method, self.endpoint, json=payload, headers=self.headers)
            response.raise_for_status()
            body = response.json()
        if not isinstance(body, dict):
            return ToolResult(tool=self.name, status="ok", data={"result": body})
        return ToolResult(tool=self.name, status="ok", data=body)


async def _run_tool_guarded(tool: AgentTool, context: ToolContext, args: dict[str, Any]) -> ToolResult:
    started = time.perf_counter()
    errors = validate_tool_args(tool.parameters, args)
    if errors:
        return ToolResult(
            tool=tool.name,
            status="error",
            message="工具参数校验失败：" + "；".join(errors[:5]),
            duration_ms=0,
        )
    try:
        coroutine = tool.run(context, args) if _accepts_args(tool.run) else tool.run(context)  # type: ignore[call-arg]
        result = await asyncio.wait_for(coroutine, timeout=tool.timeout_seconds)
    except TimeoutError:
        result = ToolResult(tool=tool.name, status="error", message=f"工具执行超时（{tool.timeout_seconds:g}s）")
    except Exception as exc:  # noqa: BLE001 - one bad tool must never break decision
        result = ToolResult(tool=tool.name, status="error", message=f"工具执行失败：{type(exc).__name__}")
        log_event(
            LOGGER,
            logging.WARNING,
            "agent.tool.failed",
            tool=tool.name,
            error_type=type(exc).__name__,
        )
    result.duration_ms = int((time.perf_counter() - started) * 1000)
    return result


class AgentToolRegistry:
    """Registry used by the hybrid runtime's controlled tool-collection phase."""

    def __init__(self, tools: Iterable[AgentTool] | None = None) -> None:
        self._tools: dict[str, AgentTool] = {}
        for tool in tools or []:
            self.register(tool)

    def register(self, tool: AgentTool, *, replace: bool = True) -> AgentTool:
        if tool.name in self._tools and not replace:
            raise ValueError(f"agent tool already registered: {tool.name}")
        self._tools[tool.name] = tool
        return tool

    def unregister(self, name: str) -> bool:
        return self._tools.pop(name, None) is not None

    def get(self, name: str) -> AgentTool | None:
        return self._tools.get(name)

    def describe_tools(self) -> list[dict[str, Any]]:
        return [tool.describe() for tool in self._tools.values()]

    def openai_tools(self, context: ToolContext | None = None) -> list[dict[str, Any]]:
        """Native tool definitions for tools relevant to the current context."""

        tools = self.select(context) if context is not None else list(self._tools.values())
        return [tool.openai_spec() for tool in tools]

    def select(self, context: ToolContext, names: list[str] | None = None) -> list[AgentTool]:
        selected: list[AgentTool] = []
        if names is not None:
            wanted = list(dict.fromkeys(names))
            tools = [self._tools[name] for name in wanted if name in self._tools]
        else:
            tools = list(self._tools.values())
        for tool in tools:
            try:
                if tool.should_run(context):
                    selected.append(tool)
            except Exception as exc:  # noqa: BLE001 - a broken predicate must not break decisions
                log_event(
                    LOGGER,
                    logging.WARNING,
                    "agent.tool.predicate_failed",
                    tool=tool.name,
                    error_type=type(exc).__name__,
                )
        return selected

    async def execute_one(
        self, context: ToolContext, name: str, args: dict[str, Any] | None = None
    ) -> ToolResult:
        """Execute a single named tool with timeout, validation and error isolation."""

        tool = self._tools.get(name)
        if tool is None:
            return ToolResult(tool=name, status="error", message=f"未注册的工具：{name}")
        result = await _run_tool_guarded(tool, context, args or {})
        log_event(
            LOGGER,
            logging.INFO if result.status == "ok" else logging.WARNING,
            "agent.tool.completed",
            tool=name,
            status=result.status,
            duration_ms=result.duration_ms,
        )
        return result

    async def execute(
        self,
        context: ToolContext,
        *,
        names: list[str] | None = None,
        args_by_name: dict[str, dict[str, Any]] | None = None,
    ) -> list[ToolResult]:
        """Execute selected tools sequentially and isolate every failure."""

        results: list[ToolResult] = []
        for tool in self.select(context, names):
            args = (args_by_name or {}).get(tool.name, {})
            result = await _run_tool_guarded(tool, context, args)
            results.append(result)
            log_event(
                LOGGER,
                logging.INFO if result.status == "ok" else logging.WARNING,
                "agent.tool.completed",
                tool=tool.name,
                status=result.status,
                duration_ms=result.duration_ms,
            )
        return results


def _selected_order_facts(context: ToolContext, args: dict[str, Any] | None = None) -> list[dict[str, Any]]:
    order_ids = list(context.order_ids)
    if args and isinstance(args.get("order_ids"), list):
        requested = {str(item).strip() for item in args["order_ids"] if str(item).strip()}
        # Only allow narrowing within already-associated session orders.
        order_ids = [order_id for order_id in order_ids if order_id in requested]
    if not order_ids:
        return []
    return selected_facts(context.conversation, order_ids)


def _order_fact_lookup(context: ToolContext, args: dict[str, Any] | None = None) -> dict[str, Any] | None:
    facts = _selected_order_facts(context, args)
    if not facts:
        return None
    timestamps = context.conversation.get("fact_timestamps")
    timestamps = timestamps if isinstance(timestamps, dict) else {}
    matched_order_ids = list(dict.fromkeys(str(fact.get("order_id") or "") for fact in facts if fact.get("order_id")))
    observed_at = max(
        (
            str(timestamps.get(f"{kind}:{order_id}") or "")
            for order_id in (matched_order_ids or context.order_ids)
            for kind in ("order", "logistics")
        ),
        default="",
    ) or None
    return {
        "source": "session_snapshot",
        "observed_at": observed_at,
        "association_status": str(context.conversation.get("association_status") or ""),
        "order_ids": matched_order_ids or list(context.order_ids),
        "facts": facts,
    }


def _order_fact_should_run(context: ToolContext) -> bool:
    return bool(_selected_order_facts(context))


def _builtin_tools() -> list[AgentTool]:
    """Real read-only tools available without external configuration."""

    return [
        FunctionTool(
            name="order_fact_lookup",
            description="读取当前会话中已缓存的订单/物流事实快照（只读，非平台实时查询）；可选传入 order_ids 只查特定订单。",
            func=_order_fact_lookup,
            should_run=_order_fact_should_run,
            timeout_seconds=2.0,
            prefetch=True,
            parameters={
                "type": "object",
                "properties": {
                    "order_ids": {"type": "array", "items": {"type": "string"}, "maxItems": 5},
                },
                "additionalProperties": False,
            },
        )
    ]


def _when_predicate(when: str) -> ToolPredicate | None:
    if when == "orders":
        return lambda context: bool(context.order_ids)
    if when == "products":
        return lambda context: bool(context.product_ids)
    if when == "attachments":
        return lambda context: bool(context.attachment_ids)
    if when == "always":
        return None
    raise ValueError("unsupported when predicate")


def _valid_parameters_schema(raw: Any) -> dict[str, Any] | None:
    if not isinstance(raw, dict) or raw.get("type") != "object":
        return None
    if not isinstance(raw.get("properties"), dict):
        return None
    return raw


def load_configured_http_tools(raw: str | None = None) -> list[HttpAgentTool]:
    """Load opt-in HTTP tools from ``CS_AGENT_HTTP_TOOLS`` JSON config."""

    source = (os.getenv("CS_AGENT_HTTP_TOOLS", "") if raw is None else raw).strip()
    if not source:
        return []
    try:
        entries = json.loads(source)
    except json.JSONDecodeError:
        log_event(LOGGER, logging.WARNING, "agent.tool.config_invalid", error_type="JSONDecodeError")
        return []
    if not isinstance(entries, list):
        log_event(LOGGER, logging.WARNING, "agent.tool.config_invalid", error_type="TypeError")
        return []
    tools: list[HttpAgentTool] = []
    names: set[str] = set()
    for entry in entries[:50]:
        if not isinstance(entry, dict):
            continue
        name = str(entry.get("name") or "").strip()
        endpoint = str(entry.get("endpoint") or "").strip()
        parsed = urlparse(endpoint)
        if (
            not re.fullmatch(r"[a-z][a-z0-9_]{1,63}", name)
            or name in names
            or parsed.scheme not in {"http", "https"}
            or not parsed.hostname
            or parsed.username is not None
            or parsed.password is not None
        ):
            log_event(LOGGER, logging.WARNING, "agent.tool.config_skipped", tool=name[:64] or None)
            continue
        method = str(entry.get("method") or "POST").upper()
        when = str(entry.get("when") or "always").strip().lower()
        try:
            should_run = _when_predicate(when)
        except ValueError:
            log_event(LOGGER, logging.WARNING, "agent.tool.config_skipped", tool=name, reason="when")
            continue
        if method not in {"GET", "POST", "PUT", "PATCH"}:
            log_event(LOGGER, logging.WARNING, "agent.tool.config_skipped", tool=name, reason="method")
            continue
        try:
            timeout = float(entry.get("timeout_seconds", 5.0))
        except (TypeError, ValueError):
            timeout = 5.0
        timeout = max(0.2, min(timeout, 30.0))
        headers_value = entry.get("headers")
        headers: dict[str, str] = {}
        if isinstance(headers_value, dict):
            for key, value in list(headers_value.items())[:20]:
                if isinstance(key, str) and isinstance(value, str) and key.strip():
                    headers[key.strip()] = value
        parameters = _valid_parameters_schema(entry.get("parameters"))
        template_value = entry.get("payload_template")
        payload_template = template_value if isinstance(template_value, dict) else None
        tools.append(
            HttpAgentTool(
                name=name,
                description=str(entry.get("description") or "外部 HTTP 工具")[:200],
                endpoint=endpoint,
                method=method,
                headers=headers,
                timeout_seconds=timeout,
                should_run=should_run,
                parameters=parameters,
                payload_template=payload_template,
            )
        )
        names.add(name)
    return tools


def build_default_tool_registry(raw_http_tools: str | None = None) -> AgentToolRegistry:
    """Build the default registry from built-in tools plus opt-in HTTP tools."""

    registry = AgentToolRegistry(_builtin_tools())
    for tool in load_configured_http_tools(raw_http_tools):
        registry.register(tool)
    return registry


DEFAULT_TOOL_REGISTRY = build_default_tool_registry()


def default_tool_registry() -> AgentToolRegistry:
    """Return the process-wide registry used unless a caller injects another one."""

    return DEFAULT_TOOL_REGISTRY


def register_agent_tool(tool: AgentTool) -> AgentTool:
    """Register a tool in the process-wide default registry."""

    return default_tool_registry().register(tool)
