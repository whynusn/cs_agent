"""Dual-channel Qianniu reverse-engineering probe.

Runs the reverse-engineered Taobao IM direct channel and the ACCS H5 channel
side by side against one authenticated cookie jar, prints sanitized frame
diagnostics, pulls the conversation list and history, and reports which
channel actually carries buyer messages.

Usage:
  QIANNIU_COOKIE='cookie2=...; _m_h5_tk=...; unb=...; _nk_=...' \
      uv run python -m cs_agent.connectors.qianniu_probe --mode both --duration 60

The probe never prints cookies, tokens, or raw message payloads.
"""

from __future__ import annotations

import argparse
import asyncio
import contextlib
import json
import os
from typing import Any

from cs_agent.connectors.qianniu_accs_ws import QianniuAccsWsConnector
from cs_agent.connectors.qianniu_direct_ws import QianniuDirectWsConnector


class CookieContext:
    """Minimal Playwright-context stand-in built from a raw cookie string."""

    def __init__(self, cookie_string: str, domain: str = ".taobao.com") -> None:
        self._cookies: list[dict[str, str]] = []
        for pair in cookie_string.split(";"):
            pair = pair.strip()
            if not pair or "=" not in pair:
                continue
            name, _, value = pair.partition("=")
            self._cookies.append({"name": name.strip(), "value": value.strip(), "domain": domain, "path": "/"})

    async def cookies(self) -> list[dict[str, str]]:
        return list(self._cookies)


def _summarize_event(event: Any) -> dict[str, Any]:
    return {
        "event_id": event.event_id,
        "conversation_id": event.conversation_id,
        "event_type": event.event_type,
        "occurred_at": event.occurred_at.isoformat(),
        "has_text": bool(event.message_text),
        "attachments": len(event.attachments),
    }


async def _drain_events(connector: Any, sink: list[dict[str, Any]]) -> None:
    try:
        async for event in connector.events():
            sink.append(_summarize_event(event))
    except asyncio.CancelledError:
        raise
    except Exception:  # noqa: BLE001 - probe must always print its report
        return


async def run_direct_probe(context: Any, *, duration: float, conversation_limit: int) -> dict[str, Any]:
    """Exercise the direct IMPaaS channel: handshake, pull, and push listen."""

    connector = QianniuDirectWsConnector(context, shop_id="qianniu-probe-direct")
    events: list[dict[str, Any]] = []
    report: dict[str, Any] = {"channel": "direct_ws", "errors": []}
    drain_task = asyncio.create_task(_drain_events(connector, events))
    try:
        await connector.start()
        report["handshake"] = "ok"
        conversations = await connector.list_conversations()
        report["conversations"] = [
            {
                "cid": item["cid"],
                "pairFirst": item.get("pairFirst"),
                "pairSecond": item.get("pairSecond"),
                "modifyTime": item.get("modifyTime"),
                "redPoint": item.get("redPoint"),
            }
            for item in conversations[:conversation_limit]
        ]
        histories: list[dict[str, Any]] = []
        for item in conversations[:conversation_limit]:
            with contextlib.suppress(Exception):
                body = await connector.list_user_messages(item["cid"])
                histories.append(
                    {
                        "cid": item["cid"],
                        "has_more": body.get("hasMore"),
                        "message_count": len(body.get("userMessageModels") or []),
                    }
                )
        report["history"] = histories
    except Exception as exc:  # noqa: BLE001 - report instead of raising
        report["errors"].append(f"setup:{type(exc).__name__}:{exc}")
    await asyncio.sleep(duration)
    await connector.close()
    with contextlib.suppress(asyncio.CancelledError):
        await drain_task
    report["diagnostics"] = connector.diagnostics()
    report["events"] = events
    return report


async def run_accs_probe(context: Any, *, duration: float) -> dict[str, Any]:
    """Open the ACCS H5 channel and report what the server pushes."""

    connector = QianniuAccsWsConnector(context, shop_id="qianniu-probe-accs")
    events: list[dict[str, Any]] = []
    report: dict[str, Any] = {"channel": "accs_ws", "errors": []}
    drain_task = asyncio.create_task(_drain_events(connector, events))
    try:
        await connector.start()
        report["handshake"] = "ok"
    except Exception as exc:  # noqa: BLE001 - report instead of raising
        report["errors"].append(f"setup:{type(exc).__name__}:{exc}")
    await asyncio.sleep(duration)
    await connector.close()
    with contextlib.suppress(asyncio.CancelledError):
        await drain_task
    report["diagnostics"] = connector.diagnostics()
    report["events"] = events
    return report


async def run(args: argparse.Namespace) -> dict[str, Any]:
    cookie_string = args.cookie or os.getenv("QIANNIU_COOKIE", "")
    context: Any
    if cookie_string:
        context = CookieContext(cookie_string)
    else:
        from playwright.async_api import async_playwright

        playwright = await async_playwright().start()
        browser_context = await playwright.chromium.launch_persistent_context(
            user_data_dir=args.profile, headless=False
        )
        context = browser_context

    # Keep the push probe clean: history pulls are explicit below.
    os.environ.setdefault("CS_AGENT_QIANNIU_POLL_INTERVAL", "0")
    results: dict[str, Any] = {"duration": args.duration}
    if args.mode in {"direct", "both"}:
        results["direct"] = await run_direct_probe(context, duration=args.duration, conversation_limit=args.limit)
    if args.mode in {"accs", "both"}:
        results["accs"] = await run_accs_probe(context, duration=args.duration)
    if not cookie_string and context is browser_context:
        await browser_context.close()
        await playwright.stop()
    return results


def main() -> None:
    parser = argparse.ArgumentParser(description="Qianniu dual-channel WebSocket probe")
    parser.add_argument("--mode", choices={"direct", "accs", "both"}, default="both")
    parser.add_argument("--duration", type=float, default=30.0, help="seconds to listen after setup")
    parser.add_argument("--limit", type=int, default=5, help="conversations to pull history for")
    parser.add_argument("--cookie", default="", help="raw cookie string; overrides QIANNIU_COOKIE")
    parser.add_argument("--profile", default="data/browser_profiles/qianniu", help="playwright profile directory")
    args = parser.parse_args()
    report = asyncio.run(run(args))
    print(json.dumps(report, ensure_ascii=False, indent=2, default=str))


if __name__ == "__main__":
    main()
