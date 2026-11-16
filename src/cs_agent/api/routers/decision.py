"""Decision generation endpoints: sync, SSE stream, and runtime diagnostics."""

from __future__ import annotations

import asyncio
import contextlib
import json
import os

from fastapi import APIRouter, Depends
from fastapi.responses import StreamingResponse

from cs_agent.api.deps import get_store
from cs_agent.decision.graph import LangGraphDecisionService, create_decision_service
from cs_agent.decision.tools import default_tool_registry
from cs_agent.schemas import DecisionRequest, DecisionResponse
from cs_agent.storage.sqlite import SQLiteStore

router = APIRouter()


@router.get("/v1/agent/tools")
async def list_agent_tools() -> dict[str, object]:
    """List tools available to the LangGraph decision runtime."""

    items = default_tool_registry().describe_tools()
    return {"items": items, "total": len(items)}


@router.get("/v1/agent/graph")
async def describe_agent_graph() -> dict[str, object]:
    """Return the current agent graph and registered tools for diagnostics."""

    return {
        "runtime": os.getenv("CS_AGENT_AGENT_RUNTIME", "langgraph"),
        "graph": LangGraphDecisionService.graph_definition(),
        "tools": default_tool_registry().describe_tools(),
    }


@router.post("/v1/context/decision", response_model=DecisionResponse)
async def build_decision_context(request: DecisionRequest, store: SQLiteStore = Depends(get_store)) -> DecisionResponse:
    """Build a grounded local recommendation and operator signals."""

    return await create_decision_service(store).decide(request)


@router.post("/v1/context/decision/stream")
async def stream_decision_context(request: DecisionRequest, store: SQLiteStore = Depends(get_store)) -> StreamingResponse:
    """Stream decision stages and model deltas as server-sent events."""

    async def events():
        queue: asyncio.Queue[dict[str, object] | None] = asyncio.Queue()

        async def stage(message: str) -> None:
            await queue.put({"event": "stage", "data": {"message": message}})

        async def token(delta: str) -> None:
            await queue.put({"event": "token", "data": {"text": delta}})

        async def partial(data: dict[str, object]) -> None:
            await queue.put({"event": "partial", "data": data})

        async def produce() -> None:
            try:
                result = await create_decision_service(store).decide(
                    request, on_stage=stage, on_token=token, on_partial=partial
                )
                await queue.put({"event": "result", "data": result.model_dump(mode="json")})
            except Exception as exc:  # noqa: BLE001 - stream must close with a safe client error
                await queue.put({"event": "error", "data": {"message": f"决策生成失败：{type(exc).__name__}"}})
            finally:
                await queue.put(None)

        task = asyncio.create_task(produce())
        try:
            while True:
                item = await queue.get()
                if item is None:
                    break
                yield f"event: {item['event']}\ndata: {json.dumps(item['data'], ensure_ascii=False)}\n\n"
        finally:
            if not task.done():
                task.cancel()
                with contextlib.suppress(asyncio.CancelledError):
                    await task

    return StreamingResponse(
        events(),
        media_type="text/event-stream",
        headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no"},
    )
