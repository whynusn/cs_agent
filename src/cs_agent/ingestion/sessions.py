"""Session identity, resolution and canonical key helpers."""

from __future__ import annotations

import base64
import hashlib
import json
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
        buyer_id = str((evidence or {}).get("buyer_id") or "").strip() or None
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
            if buyer_id:
                promoted = self._promote_matching_provisional(
                    platform=platform,
                    shop_id=shop_id,
                    account_id=account_id,
                    conversation_id=conversation_id,
                    buyer_id=buyer_id,
                    evidence=evidence or {},
                )
                if promoted is not None:
                    return promoted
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
            if buyer_id:
                # Reuse an existing active session already associated with this buyer
                # (e.g. events whose conversation id was dropped by the capture layer).
                active_match = self._find_recent_active_for_buyer(
                    platform=platform,
                    shop_id=shop_id,
                    account_id=account_id,
                    buyer_id=buyer_id,
                )
                if active_match is not None:
                    self.store.touch_session(str(active_match["session_id"]))
                    return SessionResolution(
                        matched=True,
                        state=str(active_match["state"]),
                        session_id=str(active_match["session_id"]),
                        session_key=str(active_match["session_key"]),
                        confidence=0.8,
                        match_reason=["buyer_active_session_fallback"],
                    )
                digest = hashlib.sha256(
                    f"{platform}|{shop_id}|{account_id}|{buyer_id}".encode()
                ).hexdigest()[:24]
                provisional_conversation = f"{_PROVISIONAL_PREFIX}{digest}"
            else:
                provisional_conversation = f"{_PROVISIONAL_PREFIX}{uuid.uuid4().hex}"
            existing_prov = self.store.get_session_by_identity(
                platform, shop_id, account_id, provisional_conversation
            )
            if existing_prov:
                self.store.touch_session(str(existing_prov["session_id"]))
                return SessionResolution(
                    matched=existing_prov["state"] != "provisional",
                    state=str(existing_prov["state"]),
                    session_id=str(existing_prov["session_id"]),
                    session_key=str(existing_prov["session_key"]),
                    confidence=0.6 if existing_prov["state"] == "provisional" else 0.9,
                    match_reason=["stable_provisional_buyer"],
                )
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
                payload={"evidence": evidence or {}, "provisional": True, "buyer_id": buyer_id},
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

    @staticmethod
    def _payload_dict(row: dict[str, Any]) -> dict[str, Any]:
        raw = row.get("payload")
        if isinstance(raw, dict):
            return raw
        if isinstance(raw, str):
            try:
                parsed = json.loads(raw)
                return parsed if isinstance(parsed, dict) else {}
            except ValueError:
                return {}
        return {}

    def _row_buyer_id(self, row: dict[str, Any]) -> str:
        payload = self._payload_dict(row)
        buyer = payload.get("buyer_id") or self._payload_dict(
            {"payload": payload.get("evidence")}
        ).get("buyer_id")
        return str(buyer or "").strip()

    def _find_recent_active_for_buyer(
        self, *, platform: str, shop_id: str, account_id: str, buyer_id: str
    ) -> dict[str, Any] | None:
        for row in self.store.find_sessions(platform, shop_id, account_id=account_id):
            if row.get("state") == "provisional":
                continue
            if self._row_buyer_id(row) == buyer_id:
                return row
        return None

    def _promote_matching_provisional(
        self,
        *,
        platform: str,
        shop_id: str,
        account_id: str,
        conversation_id: str,
        buyer_id: str,
        evidence: dict[str, Any],
    ) -> SessionResolution | None:
        matches = [
            row
            for row in self.store.find_sessions(platform, shop_id, account_id=account_id)
            if row.get("state") == "provisional" and self._row_buyer_id(row) == buyer_id
        ]
        if len(matches) != 1:
            return None
        row = matches[0]
        old_key = str(row["session_key"])
        new_key = session_key(platform, shop_id, account_id, conversation_id)
        payload = self._payload_dict(row)
        payload.update(
            {
                "provisional": False,
                "buyer_id": buyer_id,
                "previous_session_key": old_key,
                "promotion_evidence": evidence,
            }
        )
        promoted = self.store.promote_session_identity(
            str(row["session_id"]),
            conversation_id=conversation_id,
            session_key=new_key,
            payload=payload,
        )
        if not promoted:
            return None
        self.store.add_audit(
            actor="session-service",
            action="session.provisional_promoted",
            object_type="session",
            object_id=str(row["session_id"]),
            details={
                "platform": platform,
                "shop_id": shop_id,
                "old_session_key": old_key,
                "new_session_key": new_key,
                "conversation_id": conversation_id,
            },
        )
        return SessionResolution(
            matched=True,
            state="active",
            session_id=str(row["session_id"]),
            session_key=new_key,
            confidence=0.92,
            match_reason=["promoted_provisional", "buyer_id"],
        )
