"""Canonical focus-state interpretation shared by T7 uploads and T5 WebSocket."""

from __future__ import annotations

from typing import Any

from cs_agent.decision.scheduler import DecisionScheduler
from cs_agent.overlay.hub import OverlayHub

# Native focus/mod.rs records session_switch / focus_gained / focus_cleared /
# focus_refresh; older clients and console diagnostics use active/focused/open.
FOCUS_ACTIVE_STATES = frozenset({
    "active",
    "focused",
    "open",
    "session_switch",
    "focus_gained",
    "focus_refresh",
})
FOCUS_CLEARED_STATES = frozenset({
    "focus_cleared",
    "closed",
    "blur",
    "inactive",
})


def resolve_focus_key(entries: list[dict[str, Any]]) -> tuple[str | None, bool]:
    """Return ``(focused_session_key, observed)`` from newest to oldest entries.

    A cleared state wins over older active entries, while an active entry with
    a concrete session key wins over an older cleared one.  Unknown states are
    ignored so non-focus audit entries never overwrite the current focus.
    """

    for entry in reversed(entries):
        if not isinstance(entry, dict):
            continue
        state = str(entry.get("state") or "").strip().lower()
        session_key = str(entry.get("session_key") or "").strip() or None
        if state in FOCUS_CLEARED_STATES:
            return None, True
        if state in FOCUS_ACTIVE_STATES:
            if session_key:
                return session_key, True
            if state == "focus_refresh":
                return None, True
    return None, False


async def apply_focus_update(
    hub: OverlayHub | None,
    scheduler: DecisionScheduler | None,
    session_key: str | None,
    *,
    source: str,
) -> None:
    """Update scheduler priority and broadcast the focus change to overlay clients."""

    if scheduler is not None:
        setter = getattr(scheduler, "set_focused_session", None)
        if setter is not None:
            await setter(session_key)
    if hub is not None:
        await hub.publish_focus(session_key, source=source)
