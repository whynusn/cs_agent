"""Standard v1 platform-event ingestion and reliable processing."""

from __future__ import annotations

import json
import logging
from typing import Any

from cs_agent.core.logging import log_event
from cs_agent.ingestion.sessions import SessionService, parse_timestamp
from cs_agent.schemas import Attachment, PlatformEvent, PlatformEventResponse
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)

_ALLOWED_MESSAGE_TYPES = {
    "platform.message.created",
    "platform.customer.updated",
    "platform.order.updated",
    "platform.logistics.updated",
    "platform.attachment.created",
}


class EventValidationError(ValueError):
    """Raised when an event violates the v1 protocol."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


class IngestionService:
    """Persist standard events, apply them to sessions, and quarantine failures."""

    HANDLER = "standard_v1"

    def __init__(self, store: SQLiteStore, sessions: SessionService | None = None) -> None:
        self.store = store
        self.sessions = sessions or SessionService(store)

    def ingest_standard(self, event: dict[str, Any], *, process: bool = True) -> PlatformEventResponse:
        """Validate, persist, and process one v1 event."""

        envelope = self.validate_standard(event)
        payload = envelope["payload"]
        message = payload.get("message") or {}
        account_id = str(payload.get("account_id") or payload.get("operator_account") or "").strip() or None
        source_message_id = str(
            message.get("source_message_id") or payload.get("source_message_id") or payload.get("mid") or ""
        ).strip()
        idempotency_key = str(envelope.get("idempotency_key") or "").strip()
        dedup_key = idempotency_key or (
            f"{payload['platform']}|{payload['shop_id']}|{account_id or '_'}|{source_message_id or envelope['event_id']}"
        )
        occurred_at = parse_timestamp(envelope.get("occurred_at") or envelope.get("sent_at"))
        inserted, existing_event_id = self.store.save_standard_event(
            envelope,
            dedup_key=dedup_key,
            account_id=account_id,
            occurred_at=occurred_at,
        )
        if not inserted:
            event_id = existing_event_id or str(envelope["event_id"])
            row = self.store.get_event_row(event_id) or {}
            session_id = row.get("session_id")
            session = self.store.get_session(session_id) if session_id else None
            conversation_id = str(payload.get("conversation_id") or row.get("conversation_id") or "")
            log_event(
                LOGGER,
                logging.INFO,
                "platform.event.duplicate",
                event_id=event_id,
                platform=payload["platform"],
                conversation_id=conversation_id,
                collector_id=envelope.get("producer_instance"),
            )
            return PlatformEventResponse(
                accepted=True,
                duplicate=True,
                event_id=event_id,
                conversation_id=conversation_id,
                context_revision=int(session["revision"]) if session else 0,
                association_status="confirmed" if account_id and conversation_id else "ambiguous",
                session_id=session_id,
                session_key=session.get("session_key") if session else None,
                session_state=session.get("state") if session else None,
            )

        event_id = str(envelope["event_id"])
        if process:
            self.process_event(event_id)
        row = self.store.get_event_row(event_id) or {}
        session_id = row.get("session_id")
        session = self.store.get_session(session_id) if session_id else None
        conversation_id = str(payload.get("conversation_id") or "")
        association_status = (
            "confirmed" if account_id and conversation_id else "ambiguous" if conversation_id or account_id else "missing"
        )
        log_event(
            LOGGER,
            logging.INFO,
            "platform.event.accepted",
            event_id=event_id,
            platform=payload["platform"],
            conversation_id=conversation_id,
            collector_id=envelope.get("producer_instance"),
            session_id=session_id,
            session_state=session.get("state") if session else None,
        )
        return PlatformEventResponse(
            accepted=True,
            duplicate=False,
            event_id=event_id,
            conversation_id=conversation_id,
            context_revision=int(session["revision"]) if session else 0,
            association_status=association_status,
            session_id=session_id,
            session_key=session.get("session_key") if session else None,
            session_state=session.get("state") if session else None,
        )

    @staticmethod
    def validate_standard(event: dict[str, Any]) -> dict[str, Any]:
        """Validate one v1 envelope and return it unchanged when valid."""

        if not isinstance(event, dict):
            raise EventValidationError("SCHEMA_INVALID", "event must be an object")
        if str(event.get("schema_version") or "").strip() != "1.0":
            raise EventValidationError("SCHEMA_INVALID", "schema_version must be 1.0")
        event_id = str(event.get("event_id") or "").strip()
        message_type = str(event.get("message_type") or "").strip()
        payload = event.get("payload")
        if not event_id:
            raise EventValidationError("SCHEMA_INVALID", "event_id is required")
        if message_type not in _ALLOWED_MESSAGE_TYPES:
            raise EventValidationError("SCHEMA_INVALID", "message_type is invalid")
        for field in ("producer", "producer_instance", "idempotency_key"):
            if not str(event.get(field) or "").strip():
                raise EventValidationError("SCHEMA_INVALID", f"{field} is required")
        sequence = event.get("sequence")
        if isinstance(sequence, bool) or not isinstance(sequence, int) or sequence < 0:
            raise EventValidationError("SCHEMA_INVALID", "sequence must be a non-negative integer")
        if not isinstance(payload, dict):
            raise EventValidationError("SCHEMA_INVALID", "payload must be an object")
        platform = str(payload.get("platform") or "").strip()
        shop_id = str(payload.get("shop_id") or "").strip()
        if not platform or not shop_id:
            raise EventValidationError("SCHEMA_INVALID", "payload.platform and payload.shop_id are required")
        for field in ("occurred_at", "sent_at"):
            if not str(event.get(field) or "").strip():
                raise EventValidationError("SCHEMA_INVALID", f"{field} is required")
        try:
            parse_timestamp(event.get("occurred_at") or event.get("sent_at"))
            parse_timestamp(event.get("sent_at") or event.get("occurred_at"))
        except (ValueError, TypeError) as exc:
            raise EventValidationError("SCHEMA_INVALID", "event timestamp is invalid") from exc
        if message_type == "platform.message.created":
            message = payload.get("message")
            if not isinstance(message, dict):
                raise EventValidationError("SCHEMA_INVALID", "payload.message is required")
            text = str(message.get("text") or "").strip()
            attachments = message.get("attachments") or []
            if not text and not attachments:
                raise EventValidationError("SCHEMA_INVALID", "message.text or attachments are required")
        return event

    def process_event(self, event_id: str) -> bool:
        """Apply one stored event, moving failures to the dead-letter table."""

        row = self.store.get_event_row(event_id)
        if row is None:
            raise ValueError("event not found")
        try:
            envelope = json.loads(row["payload"])
            self.store.set_event_status(event_id, "running")
            self._apply_standard(envelope, row)
            self.store.set_event_status(event_id, "done")
            self.store.delete_dead_letter(event_id)
            return True
        except Exception as exc:  # noqa: BLE001 - failures are quarantined for replay
            error_code = "PROCESSING_ERROR"
            error_message = f"{type(exc).__name__}: {exc}"
            self.store.set_event_status(event_id, "dead", error=error_message)
            self.store.save_dead_letter(event_id, json.loads(row["payload"]), error_code, error_message)
            log_event(
                LOGGER,
                logging.WARNING,
                "platform.event.dead_letter",
                event_id=event_id,
                error_code=error_code,
                error_type=type(exc).__name__,
            )
            return False

    def replay_dead_letter(self, event_id: str) -> bool:
        """Retry one quarantined event; keep it quarantined while it still fails."""

        dead = self.store.get_dead_letter(event_id)
        if dead is None:
            return False
        succeeded = self.process_event(event_id)
        if succeeded:
            self.store.delete_dead_letter(event_id)
        else:
            self.store.increment_dead_letter_replay(event_id)
        return succeeded

    def _apply_standard(self, envelope: dict[str, Any], row: dict[str, Any]) -> None:
        payload = envelope.get("payload") or {}
        platform = str(payload.get("platform") or "")
        shop_id = str(payload.get("shop_id") or "")
        account_id = str(payload.get("account_id") or payload.get("operator_account") or "").strip() or None
        conversation_id = str(payload.get("conversation_id") or "").strip() or None
        message = payload.get("message") or {}
        actor = payload.get("actor") or {}
        source = payload.get("source") or {}
        direction = str(payload.get("direction") or "").strip().lower()
        actor_id = str(actor.get("id") or "").strip() or None
        default_actor_type = (
            "agent"
            if direction == "out" or (account_id and actor_id and actor_id == account_id)
            else "customer"
        )
        actor_type = str(actor.get("type") or default_actor_type)
        if actor_type == "agent" and not actor_id:
            actor_id = account_id
        buyer_id = (
            str(payload.get("buyer_id") or "").strip()
            or (actor_id if actor_type == "customer" else "")
            or None
        )
        order_ids = [str(item) for item in (payload.get("order_ids") or []) if str(item).strip()]
        occurred_at = parse_timestamp(envelope.get("occurred_at") or row["occurred_at"])
        resolution = self.sessions.resolve(
            platform=platform,
            shop_id=shop_id,
            account_id=account_id,
            conversation_id=conversation_id,
            evidence={"producer_instance": envelope.get("producer_instance"), "source": source},
        )
        session_id = resolution.session_id
        attachments = message.get("attachments") or []
        if session_id and resolution.session_key:
            self.store.bind_event_session(str(envelope["event_id"]), str(session_id), resolution.session_key)
        if resolution.state == "ambiguous":
            # The event is accepted as a platform fact, but it must not create a
            # falsely bound session when the customer-service account is unknown.
            # Order evidence is still persisted for the conversation so the next
            # request can resolve the association instead of losing it.
            if conversation_id:
                try:
                    ambiguous_event = PlatformEvent(
                        event_id=str(envelope["event_id"]),
                        platform=platform,
                        shop_id=shop_id,
                        conversation_id=conversation_id,
                        event_type="message" if envelope.get("message_type") == "platform.message.created" else "customer_update",
                        occurred_at=occurred_at,
                        collector_id=str(envelope.get("producer_instance") or "") or None,
                        operator_account=account_id,
                        buyer_id=buyer_id,
                        order_ids=order_ids,
                        message_text=str(message.get("text") or "") or None,
                        attachments=[Attachment.model_validate(item) for item in attachments if isinstance(item, dict)],
                        payload={"standard_event": True},
                    )
                    self.store.update_conversation(ambiguous_event)
                except Exception as exc:  # noqa: BLE001 - association evidence is best-effort
                    log_event(
                        LOGGER,
                        logging.INFO,
                        "platform.event.ambiguous_snapshot_skipped",
                        event_id=envelope["event_id"],
                        error_type=type(exc).__name__,
                    )
            log_event(
                LOGGER,
                logging.INFO,
                "platform.event.session_ambiguous",
                event_id=envelope["event_id"],
                conversation_id=conversation_id,
            )
            return

        if envelope.get("message_type") == "platform.message.created":
            inserted = self.store.add_session_message(
                session_id=str(session_id),
                event_id=str(envelope["event_id"]),
                source_message_id=str(message.get("source_message_id") or "") or None,
                occurred_at=occurred_at,
                actor_type=actor_type,
                actor_id=actor_id,
                message_type=str(message.get("type") or "text"),
                text=str(message.get("text") or "") or None,
                attachments=attachments if isinstance(attachments, list) else [],
                payload={"source": source},
            )
            if not inserted:
                # A duplicate delivery can reach processing when legacy rows were
                # inserted before the dedup index existed. Keep revision stable.
                self.store.set_event_status(str(envelope["event_id"]), "done")
                return
        else:
            self.store.bump_session_revision(str(session_id), occurred_at)

        if conversation_id:
            try:
                legacy_event = PlatformEvent(
                    event_id=str(envelope["event_id"]),
                    platform=platform,
                    shop_id=shop_id,
                    conversation_id=conversation_id,
                    event_type="message" if envelope.get("message_type") == "platform.message.created" else "customer_update",
                    occurred_at=parse_timestamp(occurred_at),
                    collector_id=str(envelope.get("producer_instance") or "") or None,
                    operator_account=account_id,
                    buyer_id=str(actor.get("id") or "") or None,
                    order_ids=order_ids,
                    message_text=str(message.get("text") or "") or None,
                    attachments=[
                        Attachment.model_validate(item) for item in attachments if isinstance(item, dict)
                    ],
                    payload={"standard_event": True},
                )
                self.store.update_conversation(legacy_event)
            except Exception as exc:  # noqa: BLE001 - legacy snapshot is best-effort
                log_event(
                    LOGGER,
                    logging.INFO,
                    "platform.event.legacy_snapshot_skipped",
                    event_id=envelope["event_id"],
                    error_type=type(exc).__name__,
                )

    def ingest_legacy(self, event: PlatformEvent, *, process: bool = True) -> PlatformEventResponse:
        """Adapter for the pre-v1 collector protocol."""

        source_message_id = str(event.payload.get("mid") or event.event_id)
        direction = str(event.payload.get("direction") or "").strip().lower()
        actor_type = "agent" if direction == "out" else "customer"
        actor_id = event.operator_account if actor_type == "agent" else event.buyer_id
        envelope = {
            "schema_version": "1.0",
            "event_id": event.event_id,
            "message_type": "platform.message.created",
            "producer": "qianniu-collector",
            "producer_instance": event.collector_id or "legacy-collector",
            "trace_id": f"legacy_{event.event_id}",
            "causation_id": None,
            "occurred_at": event.occurred_at.isoformat(),
            "sent_at": event.occurred_at.isoformat(),
            "sequence": int(event.payload.get("sequence") or 0),
            "idempotency_key": f"qianniu|{event.shop_id}|{event.operator_account or '_'}|{source_message_id}",
            "payload": {
                "platform": event.platform,
                "shop_id": event.shop_id,
                "account_id": event.operator_account,
                "conversation_id": event.conversation_id,
                "actor": {"type": actor_type, "id": actor_id},
                "message": {
                    "source_message_id": source_message_id,
                    "type": "text",
                    "text": event.message_text,
                    "attachments": [item.model_dump() for item in event.attachments],
                },
                "source": {"capture": "legacy_adapter", "confidence": 0.9, "process_pid": None},
                "mid": source_message_id,
                "order_ids": list(event.order_ids or []),
            },
        }
        inserted, _ = self.store.save_standard_event(
            envelope,
            dedup_key=str(envelope["idempotency_key"]),
            account_id=event.operator_account,
            occurred_at=parse_timestamp(event.occurred_at),
        )
        if not inserted:
            row = self.store.get_event_row(event.event_id) or {}
            session = self.store.get_session(row["session_id"]) if row.get("session_id") else None
            conversation = self.store.get_conversation(event.conversation_id) or {}
            return PlatformEventResponse(
                accepted=True,
                duplicate=True,
                event_id=event.event_id,
                conversation_id=event.conversation_id,
                context_revision=int(session["revision"]) if session else 0,
                association_status=str(conversation.get("association_status") or "missing"),
                session_id=row.get("session_id"),
                session_key=session.get("session_key") if session else None,
                session_state=session.get("state") if session else None,
            )
        if process:
            self.process_event(event.event_id)
        row = self.store.get_event_row(event.event_id) or {}
        session = self.store.get_session(row["session_id"]) if row.get("session_id") else None
        conversation = self.store.get_conversation(event.conversation_id) or {}
        return PlatformEventResponse(
            accepted=True,
            duplicate=False,
            event_id=event.event_id,
            conversation_id=event.conversation_id,
            context_revision=int(session["revision"]) if session else 0,
            association_status=str(conversation.get("association_status") or "missing"),
            session_id=row.get("session_id"),
            session_key=session.get("session_key") if session else None,
            session_state=session.get("state") if session else None,
        )
