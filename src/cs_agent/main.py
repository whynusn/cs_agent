"""Application entry point."""

import logging
import os
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any
from uuid import uuid4

from fastapi import FastAPI
from fastapi.staticfiles import StaticFiles

from cs_agent.api.routes import router
from cs_agent.core.config import load_settings
from cs_agent.core.logging import configure_logging
from cs_agent.services.knowledge import seed_reply_style_knowledge
from cs_agent.services.overlay import OverlayHub
from cs_agent.services.scheduler import DecisionScheduler
from cs_agent.storage.sqlite import SQLiteStore

settings = load_settings()
configure_logging(settings.log_directory)


@dataclass(slots=True)
class Runtime:
    """Composed application dependencies."""

    store: SQLiteStore
    profile_root: Path
    log_file: Path
    collector_heartbeats: dict[str, dict[str, Any]] = field(default_factory=dict)
    overlay_hub: OverlayHub = field(default_factory=OverlayHub)
    decision_scheduler: DecisionScheduler | None = None


runtime = Runtime(
    store=SQLiteStore(settings.database_path),
    profile_root=settings.browser_profile_root,
    log_file=settings.log_directory / "cs-agent.jsonl",
)
runtime.decision_scheduler = DecisionScheduler(
    runtime.store,
    hub=runtime.overlay_hub,
    quiet_window_ms=int(os.getenv("CS_AGENT_DECISION_QUIET_WINDOW_MS", "1200")),
    max_wait_ms=int(os.getenv("CS_AGENT_DECISION_MAX_WAIT_MS", "4000")),
    max_concurrent_sessions=int(os.getenv("CS_AGENT_DECISION_MAX_CONCURRENT", "4")),
    decision_timeout_ms=int(os.getenv("CS_AGENT_DECISION_TIMEOUT_MS", "20000")),
)
seed_reply_style_knowledge(runtime.store)
app = FastAPI(title="CS Agent", version="0.1.0")
app.state.store = runtime.store
app.state.overlay_hub = runtime.overlay_hub
app.state.decision_scheduler = runtime.decision_scheduler


@app.get("/v1/debug/async-tasks")
async def debug_async_tasks() -> dict:
    """Dump pending asyncio task stacks to diagnose hangs."""

    import asyncio
    import io

    items = []
    for task in asyncio.all_tasks():
        if task.done():
            continue
        buffer = io.StringIO()
        task.print_stack(file=buffer)
        items.append({"name": task.get_name(), "stack": buffer.getvalue()[:1800]})
    return {"count": len(items), "tasks": items}
app.include_router(router)
frontend_dist = Path(__file__).resolve().parents[2] / "frontend" / "dist"
if frontend_dist.is_dir():
    app.mount("/", StaticFiles(directory=frontend_dist, html=True), name="frontend")


@app.middleware("http")
async def request_logging_middleware(request, call_next):
    """Attach a request ID and emit one latency record per HTTP request."""

    from cs_agent.core.logging import log_context, log_event

    request_id = request.headers.get("X-Request-ID", f"req_{uuid4().hex[:16]}")
    started = time.perf_counter()
    with log_context(request_id=request_id, http_path=request.url.path, http_method=request.method):
        try:
            response = await call_next(request)
        except Exception:
            log_event(
                logging.getLogger(__name__),
                logging.ERROR,
                "http.request.failed",
                status_code=500,
                latency_ms=round((time.perf_counter() - started) * 1000, 2),
            )
            raise
        response.headers["X-Request-ID"] = request_id
        log_event(
            logging.getLogger(__name__),
            logging.INFO,
            "http.request.completed",
            status_code=response.status_code,
            latency_ms=round((time.perf_counter() - started) * 1000, 2),
        )
        return response
