#!/usr/bin/env python3
"""Replay synthetic Qianniu-like events through the CS Agent v1 batch API.

The real Windows collector remains the production source. This tool is for
local development when Qianniu login is unavailable.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
from pathlib import Path
from typing import Any
from urllib import error, request

DEFAULT_FIXTURE = Path(__file__).resolve().parents[1] / "tests" / "fixtures" / "qianniu_events.jsonl"


def load_events(path: Path) -> list[dict[str, Any]]:
    """Load JSONL or a JSON array of standard events."""

    if not path.exists():
        raise FileNotFoundError(f"fixture not found: {path}")
    raw = path.read_text(encoding="utf-8").strip()
    if not raw:
        return []
    if path.suffix.lower() == ".jsonl":
        return [json.loads(line) for line in raw.splitlines() if line.strip()]
    value = json.loads(raw)
    if not isinstance(value, list):
        raise ValueError("JSON fixture must contain an array")
    return value


def to_batches(events: list[dict[str, Any]], batch_size: int) -> list[list[dict[str, Any]]]:
    """Split events into protocol-sized batches."""

    if batch_size < 1:
        raise ValueError("batch_size must be >= 1")
    return [events[index : index + batch_size] for index in range(0, len(events), batch_size)]


def summarize_batch(response: dict[str, Any]) -> str:
    """Format one batch response for terminal output."""

    rejected = "; ".join(
        f"{item.get('event_id', '<unknown>')}: {item.get('code', 'ERROR')}" for item in response.get("rejected", [])
    )
    return (
        f"batch={response.get('batch_id')} accepted={len(response.get('accepted', []))} "
        f"duplicates={len(response.get('duplicates', []))} rejected={len(response.get('rejected', []))}"
        + (f" [{rejected}]" if rejected else "")
    )


def post_batch(server_url: str, batch_id: str, events: list[dict[str, Any]], token: str | None, timeout: float) -> dict[str, Any]:
    """POST one batch and return the parsed per-event acknowledgement."""

    headers = {"Content-Type": "application/json"}
    if token:
        headers["X-Collector-Token"] = token
    payload = json.dumps({"batch_id": batch_id, "events": events}).encode("utf-8")
    req = request.Request(f"{server_url.rstrip('/')}/v1/platform/events/batch", data=payload, headers=headers, method="POST")
    try:
        with request.urlopen(req, timeout=timeout) as response:
            return json.loads(response.read().decode("utf-8"))
    except error.HTTPError as exc:
        detail = exc.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"HTTP {exc.code}: {detail}") from exc


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", default=os.getenv("CS_AGENT_SERVER_URL", "http://127.0.0.1:8765"))
    parser.add_argument("--fixture", type=Path, default=DEFAULT_FIXTURE)
    parser.add_argument("--batch-size", type=int, default=20)
    parser.add_argument("--loops", type=int, default=1, help="Number of full fixture passes")
    parser.add_argument("--interval", type=float, default=0.2, help="Seconds between batches")
    parser.add_argument("--timeout", type=float, default=5.0)
    parser.add_argument("--dry-run", action="store_true", help="Validate and print batches without sending")
    args = parser.parse_args(argv)

    events = load_events(args.fixture)
    batches = to_batches(events, args.batch_size)
    token = os.getenv("CS_AGENT_COLLECTOR_TOKEN")
    print(f"loaded {len(events)} events into {len(batches)} batch(es) from {args.fixture}")
    if args.dry_run:
        for index, batch in enumerate(batches, start=1):
            print(f"dry-run batch {index}: {[item['event_id'] for item in batch]}")
        return 0

    totals = {"accepted": 0, "duplicates": 0, "rejected": 0}
    for loop in range(1, max(args.loops, 1) + 1):
        for index, batch in enumerate(batches, start=1):
            batch_id = f"sim-loop{loop}-batch{index}"
            response = post_batch(args.server, batch_id, batch, token, args.timeout)
            totals["accepted"] += len(response.get("accepted", []))
            totals["duplicates"] += len(response.get("duplicates", []))
            totals["rejected"] += len(response.get("rejected", []))
            print(summarize_batch(response))
            if args.interval > 0:
                time.sleep(args.interval)
    print(
        f"done: accepted={totals['accepted']} duplicates={totals['duplicates']} rejected={totals['rejected']}"
    )
    return 1 if totals["rejected"] else 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except KeyboardInterrupt:
        print("interrupted", file=sys.stderr)
        raise SystemExit(130)
