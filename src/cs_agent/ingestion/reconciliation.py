"""Detect sequence gaps in ingested platform events (capture-loss audit)."""

from __future__ import annotations

from typing import Any

from cs_agent.storage.sqlite import SQLiteStore

_MAX_REPORTED_GAPS = 50


def reconcile_event_continuity(
    store: SQLiteStore,
    *,
    producer_instance: str | None = None,
    limit: int = 5000,
) -> dict[str, Any]:
    """Compare collector-local sequences per producer instance for missing events.

    Collector sequence numbers are monotonic per producer instance. A gap
    ``prev + 1 < current`` means at least one event was lost between the
    collector and the server. A lower sequence indicates a collector restart
    and is reported as a reset rather than a false gap.
    """

    rows = store.list_event_sequences_for_reconciliation(
        producer_instance=producer_instance, limit=limit
    )

    previous: dict[str, tuple[int, str, str | None, str | None]] = {}
    gaps: list[dict[str, Any]] = []
    resets: list[dict[str, Any]] = []
    for row in rows:
        instance = str(row.get("producer_instance") or "")
        sequence = int(row["sequence"])
        event_id = str(row["event_id"] or "")
        trace_id = str(row.get("trace_id") or "") or None
        session_key = str(row.get("session_key") or "") or None
        prior = previous.get(instance)
        if prior is not None:
            prev_sequence, prev_event_id, prev_trace, prev_session = prior
            if sequence > prev_sequence + 1:
                gaps.append({
                    "producer_instance": instance,
                    "missing_from": prev_sequence + 1,
                    "missing_to": sequence - 1,
                    "missing_count": sequence - prev_sequence - 1,
                    "before_event_id": prev_event_id,
                    "after_event_id": event_id,
                    "before_trace_id": prev_trace,
                    "after_trace_id": trace_id,
                    "session_key": session_key or prev_session,
                })
            elif sequence < prev_sequence:
                resets.append({
                    "producer_instance": instance,
                    "from_sequence": prev_sequence,
                    "to_sequence": sequence,
                    "event_id": event_id,
                })
        previous[instance] = (sequence, event_id, trace_id, session_key)

    missing_total = sum(item["missing_count"] for item in gaps)
    return {
        "checked_events": len(rows),
        "producer_instances": len(previous),
        "gap_count": len(gaps),
        "missing_total": missing_total,
        "resets": resets[:_MAX_REPORTED_GAPS],
        "gaps": gaps[:_MAX_REPORTED_GAPS],
    }
