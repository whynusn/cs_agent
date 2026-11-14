"""Session identity, resolution and canonical key helpers."""

from __future__ import annotations

import base64
import time
import uuid
from dataclasses import dataclass, field
from datetime import UTC, datetime
from typing import Any

from cs_agent.storage.sqlite import SQLiteStore

_PROVISIONAL_PREFIX = "provisional:"
_UNKNOWN_ACCOUNT = "__unknown_account__"


def _base64url(value: str) -> str:
    """Encode one identity segment without padding or path separators."""

    return base64.urlsafe_b64encode(value.encode("utf-8")).decode("ascii").rstrip("=")


def session_key(platform: str, shop_id: str, account_id: str, conversation_id: str) -> str:
    """Build the canonical external session key defined by the v1 protocol."""

    if not platform or not shop_id or not account_id or not conversation_id:
        raise ValueError("session key requires platform, shop_id, account_id and conversation_id")
    return "v1/" + "/".join(
        (platform, *(_base64url(part) for part in (shop_id, account_id, conversation_id)))
    )


def uuid7() -> str:
    """Generate a sortable UUIDv7 for internal session identifiers."""

    timestamp_ms = time.time_ns() // 1_000_000
    value = (timestamp_ms & 0xFFFFFFFFFFFF) << 80
    value |= uuid.uuid4().int & ((1 << 80) - 1)
    value = (value & ~(0xF << 76)) | (0x7 << 76)  # version 7
    value = (value & ~(0x3 << 62)) | (0x2 << 62)  # RFC/variant bits
    return str(uuid.UUID(int=value))


def parse_timestamp(value: Any) -> str:
    """Normalize an ISO timestamp to UTC ISO format."""

    if isinstance(value, datetime):
        parsed = value
    else:
        raw = str(value or "").strip()
        if not raw:
            raise ValueError("timestamp is required")
        parsed = datetime.fromisoformat(raw.replace("Z", "+00:00"))
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=UTC)
    return parsed.astimezone(UTC).isoformat()


@dataclass(slots=True)
class SessionResolution:
    """Result of resolving platform identity into an internal session."""

    matched: bool
    state: str
    session_id: str | None = None
    session_key: str | None = None
    confidence: float = 0.0
    match_reason: list[str] = field(default_factory=list)
    candidates: list[dict[str, Any]] = field(default_factory=list)

    def as_dict(self) -> dict[str, Any]:
        return {
            "matched": self.matched,
            "state": self.state,
            "session_id": self.session_id,
            "session_key": self.session_key,
            "confidence": self.confidence,
            "match_reason": self.match_reason,
            "candidates": self.candidates,
        }


class SessionService:
    """Resolve and persist the canonical business session identity."""

    def __init__(self, store: SQLiteStore) -> None:
        self.store = store

    def resolve(
        self,
        *,
        platform: str,
        shop_id: str,
        account_id: str | None = None,
        conversation_id: str | None = None,
        evidence: dict[str, Any] | None = None,
    ) -> SessionResolution:
        """Resolve a business identity, creating active or provisional sessions."""

        platform = (platform or "").strip()
        shop_id = (shop_id or "").strip()
        account_id = (account_id or "").strip() or None
        conversation_id = (conversation_id or "").strip() or None
        if not platform or not shop_id:
            raise ValueError("platform and shop_id are required")

        if account_id and conversation_id:
            existing = self.store.get_session_by_identity(platform, shop_id, account_id, conversation_id)
            if existing:
                self.store.touch_session(existing["session_id"])
                return SessionResolution(
                    matched=True,
                    state=str(existing["state"]),
                    session_id=str(existing["session_id"]),
                    session_key=str(existing["session_key"]),
                    confidence=0.99,
                    match_reason=["platform", "shop_id", "account_id", "conversation_id"],
                )
            session_id = uuid7()
            key = session_key(platform, shop_id, account_id, conversation_id)
            self.store.create_session(
                session_id=session_id,
                session_key=key,
                platform=platform,
                shop_id=shop_id,
                account_id=account_id,
                conversation_id=conversation_id,
                state="active",
                payload={"evidence": evidence or {}, "source": "resolve"},
            )
            self.store.add_audit(
                actor="session-service",
                action="session.created",
                object_type="session",
                object_id=session_id,
                details={"session_key": key, "platform": platform, "shop_id": shop_id},
            )
            return SessionResolution(
                matched=True,
                state="active",
                session_id=session_id,
                session_key=key,
                confidence=0.98,
                match_reason=["platform", "shop_id", "account_id", "conversation_id"],
            )

        if conversation_id and not account_id:
            candidates = self.store.find_sessions(platform, shop_id, conversation_id=conversation_id)
            return SessionResolution(
                matched=False,
                state="ambiguous",
                confidence=0.2,
                match_reason=["conversation_id"],
                candidates=candidates,
            )

        if account_id and not conversation_id:
            provisional_conversation = f"{_PROVISIONAL_PREFIX}{uuid.uuid4().hex}"
            session_id = uuid7()
            key = session_key(platform, shop_id, account_id, provisional_conversation)
            self.store.create_session(
                session_id=session_id,
                session_key=key,
                platform=platform,
                shop_id=shop_id,
                account_id=account_id,
                conversation_id=provisional_conversation,
                state="provisional",
                payload={"evidence": evidence or {}, "provisional": True},
            )
            self.store.add_audit(
                actor="session-service",
                action="session.provisional_created",
                object_type="session",
                object_id=session_id,
                details={"platform": platform, "shop_id": shop_id, "evidence": evidence or {}},
            )
            return SessionResolution(
                matched=False,
                state="provisional",
                session_id=session_id,
                session_key=key,
                confidence=0.45,
                match_reason=["provisional_evidence"],
            )

        return SessionResolution(
            matched=False,
            state="ambiguous",
            confidence=0.1,
            match_reason=["missing_account_and_conversation"],
        )

    def merge_provisional(
        self,
        provisional_session_id: str,
        *,
        platform: str,
        shop_id: str,
        account_id: str,
        conversation_id: str,
    ) -> SessionResolution:
        """Merge a provisional session into the stable business identity."""

        provisional = self.store.get_session(provisional_session_id)
        if provisional is None or provisional["state"] != "provisional":
            raise ValueError("provisional session not found")
        target = self.resolve(
            platform=platform,
            shop_id=shop_id,
            account_id=account_id,
            conversation_id=conversation_id,
            evidence={"merged_from": provisional_session_id},
        )
        if target.session_id and target.session_id != provisional_session_id:
            self.store.move_session_messages(provisional_session_id, target.session_id)
            self.store.delete_session(provisional_session_id)
            self.store.add_audit(
                actor="session-service",
                action="session.merged",
                object_type="session",
                object_id=target.session_id,
                details={"from_session_id": provisional_session_id},
            )
        return target
