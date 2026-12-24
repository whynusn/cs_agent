"""Standard v1 platform-event ingestion and reliable processing."""

from __future__ import annotations

import hashlib
import json
import logging
import math
import mimetypes
from typing import Any
from urllib.parse import urlparse, urlunsplit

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
_LEGACY_EVENT_TYPES = {
    "platform.message.created": "message",
    "platform.customer.updated": "customer_update",
    "platform.order.updated": "order_update",
    "platform.logistics.updated": "logistics_update",
    "platform.attachment.created": "attachment",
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
            conversation = (
                self.store.get_conversation(
                    conversation_id,
                    platform=payload.get("platform"),
                    shop_id=payload.get("shop_id"),
                    account_id=account_id,
                )
                if conversation_id
                else None
            )
            return PlatformEventResponse(
                accepted=True,
                duplicate=True,
                event_id=event_id,
                conversation_id=conversation_id,
                context_revision=int(session["revision"]) if session else 0,
                association_status=_association_status(conversation, account_id, conversation_id),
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
        conversation = (
            self.store.get_conversation(
                conversation_id,
                platform=payload.get("platform"),
                shop_id=payload.get("shop_id"),
                account_id=account_id,
            )
            if conversation_id
            else None
        )
        association_status = _association_status(conversation, account_id, conversation_id)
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
        elif message_type == "platform.order.updated":
            order = payload.get("order")
            order_id = order.get("order_id") if isinstance(order, dict) else None
            if not isinstance(order_id, str) or not order_id.strip():
                raise EventValidationError("SCHEMA_INVALID", "payload.order.order_id is required")
        elif message_type == "platform.logistics.updated":
            logistics = payload.get("logistics")
            order_id = logistics.get("order_id") if isinstance(logistics, dict) else None
            if not isinstance(order_id, str) or not order_id.strip():
                raise EventValidationError("SCHEMA_INVALID", "payload.logistics.order_id is required")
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
        order = payload.get("order") if isinstance(payload.get("order"), dict) else {}
        logistics = payload.get("logistics") if isinstance(payload.get("logistics"), dict) else {}
        order_ids = _clean_ids(payload.get("order_ids"))
        order_ids.extend(_clean_ids([order.get("order_id")]))
        order_ids.extend(_clean_ids([logistics.get("order_id")]))
        order_ids = list(dict.fromkeys(order_ids))
        order_item_ids = _clean_ids(payload.get("order_item_ids"))
        product_ids = _clean_ids(payload.get("product_ids"))
        product_ids.extend(_clean_ids(order.get("product_ids")))
        product_ids = list(dict.fromkeys(product_ids))
        fact = _normalized_fact(envelope.get("message_type"), order, logistics)
        raw_customer = payload.get("customer") if isinstance(payload.get("customer"), dict) else {}
        raw_profile = payload.get("customer_profile") if isinstance(payload.get("customer_profile"), dict) else {}
        if not raw_profile and isinstance(raw_customer.get("profile"), dict):
            raw_profile = raw_customer["profile"]
        profile_source = {**raw_customer, **raw_profile} if raw_profile else raw_customer
        customer_profile = _normalized_customer_profile(profile_source)
        occurred_at = parse_timestamp(envelope.get("occurred_at") or row["occurred_at"])
        resolution = self.sessions.resolve(
            platform=platform,
            shop_id=shop_id,
            account_id=account_id,
            conversation_id=conversation_id,
            evidence={"producer_instance": envelope.get("producer_instance"), "source": source, "buyer_id": buyer_id},
        )
        session_id = resolution.session_id
        raw_attachments = (
            message.get("attachments")
            if isinstance(message.get("attachments"), list)
            else payload.get("attachments")
            if isinstance(payload.get("attachments"), list)
            else []
        )
        if not raw_attachments and isinstance(payload.get("attachment"), dict):
            raw_attachments = [payload["attachment"]]
        source_message_id = str(
            message.get("source_message_id")
            or payload.get("source_message_id")
            or envelope.get("event_id")
            or ""
        )
        attachments = _normalized_attachments(raw_attachments, message_id=source_message_id)
        attachment_models = [Attachment.model_validate(item) for item in attachments]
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
                        event_type=_LEGACY_EVENT_TYPES.get(str(envelope.get("message_type")), "customer_update"),
                        occurred_at=occurred_at,
                        collector_id=str(envelope.get("producer_instance") or "") or None,
                        operator_account=account_id,
                        buyer_id=buyer_id,
                        order_ids=order_ids,
                        order_item_ids=order_item_ids,
                        product_ids=product_ids,
                        message_text=str(message.get("text") or "") or None,
                        attachments=attachment_models,
                        payload={"standard_event": True, "fact": fact, "customer_profile": customer_profile},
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
                trace_id=str(envelope.get("trace_id") or "") or None,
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
                    event_type=_LEGACY_EVENT_TYPES.get(str(envelope.get("message_type")), "customer_update"),
                    occurred_at=parse_timestamp(occurred_at),
                    collector_id=str(envelope.get("producer_instance") or "") or None,
                    operator_account=account_id,
                    buyer_id=buyer_id,
                    order_ids=order_ids,
                    order_item_ids=order_item_ids,
                    product_ids=product_ids,
                    message_text=str(message.get("text") or "") or None,
                    attachments=attachment_models,
                    payload={"standard_event": True, "fact": fact, "customer_profile": customer_profile},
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
                "customer_profile": _normalized_customer_profile(event.payload.get("customer_profile")),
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
            conversation = (
                self.store.get_conversation(
                    event.conversation_id,
                    platform=event.platform,
                    shop_id=event.shop_id,
                    account_id=event.operator_account,
                )
                or {}
            )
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
        conversation = (
            self.store.get_conversation(
                event.conversation_id,
                platform=event.platform,
                shop_id=event.shop_id,
                account_id=event.operator_account,
            )
            or {}
        )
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


def _association_status(
    conversation: dict[str, Any] | None,
    account_id: str | None,
    conversation_id: str,
) -> str:
    """Report the stored order association, preserving legacy identity fallback."""

    if conversation and conversation.get("order_ids"):
        status = conversation.get("association_status")
        return str(status) if status in {"confirmed", "ambiguous", "missing"} else "ambiguous"
    if account_id and conversation_id:
        return "confirmed"
    if conversation_id or account_id:
        return "ambiguous"
    return "missing"


def _clean_ids(value: Any) -> list[str]:
    """Return non-empty scalar IDs without retaining arbitrary payload objects."""

    if isinstance(value, (str, int)) and not isinstance(value, bool):
        values = [value]
    elif isinstance(value, (list, tuple)):
        values = value
    else:
        return []

    cleaned: list[str] = []
    for item in values:
        if isinstance(item, str):
            normalized = item.strip()
        elif isinstance(item, int) and not isinstance(item, bool):
            normalized = str(item)
        else:
            continue
        if normalized:
            cleaned.append(normalized)
    return cleaned


def _clean_text(value: Any) -> str:
    """Keep only expected textual fields from a platform fact."""

    return value.strip() if isinstance(value, str) else ""


def _clean_scalar_text(value: Any) -> str:
    """Accept string or integer identifiers without retaining objects."""

    if isinstance(value, str):
        return value.strip()
    if isinstance(value, int) and not isinstance(value, bool):
        return str(value)
    return ""


def _clean_quantity(value: Any) -> int | None:
    """Keep bounded non-negative integer quantities."""

    if isinstance(value, int) and not isinstance(value, bool) and 0 <= value <= 1_000_000:
        return value
    return None


def _clean_amount(value: Any) -> int | float | None:
    """Keep finite numeric amounts while excluding booleans and malformed values."""

    if isinstance(value, int) and not isinstance(value, bool):
        return value
    if isinstance(value, float) and math.isfinite(value):
        return value
    return None


_PROFILE_TEXT_FIELDS = ("buyer_nick", "nickname", "sns_nick", "display_name", "member_level", "level")
_PROFILE_INT_FIELDS = ("order_count", "total_orders")
_ATTACHMENT_URI_KEYS = (
    "uri",
    "url",
    "picUrl",
    "pic_url",
    "imageUrl",
    "image_url",
    "imgUrl",
    "fileUrl",
    "downloadUrl",
    "src",
)
_ATTACHMENT_ID_KEYS = ("attachment_id", "attachmentId", "id", "fileId", "file_id", "mediaId", "media_id")
_ATTACHMENT_TYPE_KEYS = ("content_type", "contentType", "mime_type", "mimeType")


def _safe_attachment_uri(value: Any) -> str:
    """Keep only non-credentialed http(s)/file URIs without query or fragment."""

    text = _clean_text(value)
    if not text or text.startswith("data:"):
        return ""
    try:
        parsed = urlparse(text)
    except ValueError:
        return ""
    if parsed.scheme in {"http", "https"}:
        host = parsed.hostname
        if not host:
            return ""
        try:
            port = parsed.port
        except ValueError:
            port = None
        netloc = f"{host}:{port}" if port else host
        return urlunsplit((parsed.scheme, netloc, parsed.path or "/", "", ""))
    if parsed.scheme == "file":
        return urlunsplit(("file", "", parsed.path, "", "")) if parsed.path else ""
    return ""


def _normalized_attachments(value: Any, *, message_id: str) -> list[dict[str, Any]]:
    """Normalize platform/console attachment aliases into a bounded whitelist."""

    if not isinstance(value, list):
        return []
    normalized: list[dict[str, Any]] = []
    seen: set[str] = set()
    for index, raw in enumerate(value[:8]):
        if not isinstance(raw, dict):
            continue
        raw_uri = next(
            (raw[key] for key in _ATTACHMENT_URI_KEYS if raw.get(key) not in (None, "")),
            None,
        )
        uri = _safe_attachment_uri(raw_uri)
        attachment_id = next(
            (_clean_text(raw[key]) for key in _ATTACHMENT_ID_KEYS if _clean_text(raw.get(key))),
            "",
        )
        if not attachment_id:
            if not uri:
                continue
            attachment_id = "att_" + hashlib.sha256(
                f"{message_id}|{index}|{uri}".encode()
            ).hexdigest()[:32]
        attachment_id = attachment_id[:128]
        if attachment_id in seen:
            continue
        seen.add(attachment_id)
        content_type = next(
            (_clean_text(raw[key]) for key in _ATTACHMENT_TYPE_KEYS if _clean_text(raw.get(key))),
            "",
        )
        if not content_type:
            raw_type = _clean_text(raw.get("type"))
            content_type = raw_type if raw_type.startswith("image/") else ""
        if not content_type:
            guessed = mimetypes.guess_type(urlparse(uri).path)[0] if uri else ""
            content_type = guessed or "application/octet-stream"
        file_name = next(
            (
                _clean_text(raw[key])
                for key in ("file_name", "fileName", "name")
                if _clean_text(raw.get(key))
            ),
            "",
        )
        normalized.append(
            {
                "attachment_id": attachment_id,
                "content_type": content_type[:100],
                "uri": uri,
                "file_name": file_name[:200] or None,
            }
        )
    return normalized


def _normalized_customer_profile(value: Any) -> dict[str, Any]:
    """Keep only bounded, non-contact profile fields from customer updates."""

    if not isinstance(value, dict):
        return {}
    profile: dict[str, Any] = {}
    for key in _PROFILE_TEXT_FIELDS:
        text = _clean_text(value.get(key))
        if text:
            profile[key] = text[:100]
    for key in _PROFILE_INT_FIELDS:
        number = value.get(key)
        if isinstance(number, int) and not isinstance(number, bool) and 0 <= number <= 1_000_000:
            profile[key] = number
    tags = value.get("tags")
    if isinstance(tags, list):
        cleaned_tags = []
        for item in tags[:20]:
            text = _clean_text(item)
            if text and text not in cleaned_tags:
                cleaned_tags.append(text[:50])
        if cleaned_tags:
            profile["tags"] = cleaned_tags[:10]
    return profile


def _normalized_order_items(value: Any) -> list[dict[str, Any]]:
    """Project at most 50 allowlisted order lines without copying extra keys."""

    if not isinstance(value, list):
        return []
    items: list[dict[str, Any]] = []
    for raw in value[:50]:
        if not isinstance(raw, dict):
            continue
        product_id = _clean_scalar_text(raw.get("product_id"))
        if not product_id:
            continue
        items.append(
            {
                "product_id": product_id,
                "title": _clean_text(raw.get("title"))[:200],
                "price": _clean_amount(raw.get("price")),
                "quantity": _clean_quantity(raw.get("quantity")),
            }
        )
    return items


def _normalized_fact(
    message_type: str | None,
    order: dict[str, Any],
    logistics: dict[str, Any],
) -> dict[str, Any]:
    """Project only allowlisted order/logistics fields into conversation state."""

    if message_type == "platform.order.updated" and order:
        return {
            "kind": "order",
            "order_id": _clean_text(order.get("order_id")),
            "status": _clean_text(order.get("status")),
            "product_ids": list(dict.fromkeys(_clean_ids(order.get("product_ids")))),
            "amount": _clean_amount(order.get("amount")),
            "pay_time": _clean_text(order.get("pay_time")),
            "created_at": _clean_text(order.get("created_at")),
            "items": _normalized_order_items(order.get("items")),
        }
    if message_type == "platform.logistics.updated" and logistics:
        nodes = logistics.get("nodes") if isinstance(logistics.get("nodes"), list) else []
        return {
            "kind": "logistics",
            "order_id": _clean_text(logistics.get("order_id")),
            "company": _clean_text(logistics.get("company")),
            "status": _clean_text(logistics.get("status")),
            "mail_no": _clean_text(logistics.get("mail_no")),
            "nodes": [
                {
                    "time": _clean_text(node.get("time")),
                    "description": _clean_text(node.get("description")),
                }
                for node in nodes
                if isinstance(node, dict)
                and (_clean_text(node.get("time")) or _clean_text(node.get("description")))
            ],
        }
    return {}
