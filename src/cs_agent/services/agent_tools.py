"""Extensible tool layer for the LangGraph customer-service agent.

Tools are deliberately isolated from graph orchestration. A tool receives a
read-oriented :class:`ToolContext`, returns structured data, and never mutates
conversation state directly. This keeps future product/image/cost tools easy to
plug in without changing the decision graph.
"""

from __future__ import annotations

import asyncio
import inspect
import logging
import time
from abc import ABC, abstractmethod
from collections.abc import Awaitable, Callable, Iterable
from dataclasses import dataclass, field
from typing import Any, Literal

import httpx

from cs_agent.core.logging import log_event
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
        """Attachment IDs from the request or the persisted conversation."""

        attachments = self.conversation.get("attachments") or []
        conversation_ids = [item.get("attachment_id") if isinstance(item, dict) else item for item in attachments]
        return list(dict.fromkeys([*self.request.attachment_ids, *conversation_ids]))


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


class AgentTool(ABC):
    """Base class for deterministic or remote agent tools."""

    name: str = "unnamed_tool"
    description: str = ""
    timeout_seconds: float = 5.0

    def should_run(self, context: ToolContext) -> bool:
        """Return whether this tool is relevant to the current decision."""

        return True

    @abstractmethod
    async def run(self, context: ToolContext) -> ToolResult:
        """Execute the tool and return a structured result."""

        raise NotImplementedError

    def describe(self) -> dict[str, Any]:
        """Return metadata suitable for diagnostics and console display."""

        return {"name": self.name, "description": self.description, "timeout_seconds": self.timeout_seconds}


ToolFunc = Callable[[ToolContext], "ToolResult | dict[str, Any] | None | Awaitable[ToolResult | dict[str, Any] | None]"]
ToolPredicate = Callable[[ToolContext], bool]


class FunctionTool(AgentTool):
    """Adapt a sync or async Python function to the agent tool interface."""

    def __init__(
        self,
        *,
        name: str,
        description: str,
        func: ToolFunc,
        should_run: ToolPredicate | None = None,
        timeout_seconds: float = 5.0,
    ) -> None:
        self.name = name
        self.description = description
        self.func = func
        self._should_run = should_run
        self.timeout_seconds = timeout_seconds

    def should_run(self, context: ToolContext) -> bool:
        """Use the optional predicate supplied at registration time."""

        return True if self._should_run is None else bool(self._should_run(context))

    async def run(self, context: ToolContext) -> ToolResult:
        """Call the wrapped function and normalize its return value."""

        value = self.func(context)
        if inspect.isawaitable(value):
            value = await value
        if isinstance(value, ToolResult):
            return value
        if value is None:
            return ToolResult(tool=self.name, status="skipped", message="工具未返回数据")
        if not isinstance(value, dict):
            return ToolResult(tool=self.name, status="ok", data={"result": value})
        return ToolResult(tool=self.name, status="ok", data=value)


class HttpAgentTool(AgentTool):
    """Adapter for a JSON HTTP tool endpoint that will be supplied later."""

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
        payload_builder: Callable[[ToolContext], dict[str, Any]] | None = None,
    ) -> None:
        self.name = name
        self.description = description
        self.endpoint = endpoint
        self.method = method.upper()
        self.headers = headers or {}
        self.timeout_seconds = timeout_seconds
        self._should_run = should_run
        self._payload_builder = payload_builder

    def should_run(self, context: ToolContext) -> bool:
        """Use the optional relevance predicate supplied at registration time."""

        return True if self._should_run is None else bool(self._should_run(context))

    def build_payload(self, context: ToolContext) -> dict[str, Any]:
        """Build the JSON body sent to the remote tool."""

        if self._payload_builder:
            return self._payload_builder(context)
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
        }

    async def run(self, context: ToolContext) -> ToolResult:
        """Call the configured JSON endpoint and normalize its JSON response."""

        payload = self.build_payload(context)
        async with httpx.AsyncClient(timeout=self.timeout_seconds) as client:
            response = await client.request(self.method, self.endpoint, json=payload, headers=self.headers)
            response.raise_for_status()
            body = response.json()
        if not isinstance(body, dict):
            return ToolResult(tool=self.name, status="ok", data={"result": body})
        return ToolResult(tool=self.name, status="ok", data=body)


class AgentToolRegistry:
    """Small synchronous registry used by the LangGraph tool nodes."""

    def __init__(self, tools: Iterable[AgentTool] | None = None) -> None:
        self._tools: dict[str, AgentTool] = {}
        for tool in tools or []:
            self.register(tool)

    def register(self, tool: AgentTool, *, replace: bool = True) -> AgentTool:
        """Register a tool; duplicate names are rejected unless replacement is allowed."""

        if tool.name in self._tools and not replace:
            raise ValueError(f"agent tool already registered: {tool.name}")
        self._tools[tool.name] = tool
        return tool

    def unregister(self, name: str) -> bool:
        """Remove a registered tool by name."""

        return self._tools.pop(name, None) is not None

    def get(self, name: str) -> AgentTool | None:
        """Return one registered tool by name."""

        return self._tools.get(name)

    def describe_tools(self) -> list[dict[str, Any]]:
        """Return metadata for all registered tools in registration order."""

        return [tool.describe() for tool in self._tools.values()]

    def select(self, context: ToolContext, names: list[str] | None = None) -> list[AgentTool]:
        """Select relevant tools, preserving registration order or explicit order."""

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

    async def execute(
        self,
        context: ToolContext,
        *,
        names: list[str] | None = None,
    ) -> list[ToolResult]:
        """Execute selected tools sequentially and isolate every failure."""

        results: list[ToolResult] = []
        for tool in self.select(context, names):
            started = time.perf_counter()
            try:
                result = await asyncio.wait_for(tool.run(context), timeout=tool.timeout_seconds)
            except TimeoutError:
                result = ToolResult(
                    tool=tool.name,
                    status="error",
                    message=f"工具执行超时（{tool.timeout_seconds:g}s）",
                )
            except Exception as exc:  # noqa: BLE001 - one bad tool must not break the graph
                result = ToolResult(
                    tool=tool.name,
                    status="error",
                    message=f"工具执行失败：{type(exc).__name__}",
                )
                log_event(
                    LOGGER,
                    logging.WARNING,
                    "agent.tool.failed",
                    tool=tool.name,
                    error_type=type(exc).__name__,
                )
            result.duration_ms = int((time.perf_counter() - started) * 1000)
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


DEFAULT_TOOL_REGISTRY = AgentToolRegistry()


def default_tool_registry() -> AgentToolRegistry:
    """Return the process-wide registry used unless a caller injects another one."""

    return DEFAULT_TOOL_REGISTRY


def register_agent_tool(tool: AgentTool) -> AgentTool:
    """Register a tool in the process-wide default registry."""

    return default_tool_registry().register(tool)
