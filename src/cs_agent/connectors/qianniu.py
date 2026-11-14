"""Qianniu browser-session connector.

The Qianniu web workbench does not expose one stable public browser payload
contract. This connector observes the authenticated Playwright context and
accepts message-shaped JSON from both HTTP responses and WebSocket frames.
The platform-specific parsing stays here; the rest of the runtime only
receives :class:`PlatformEvent` values.
"""

from __future__ import annotations

import asyncio
import contextlib
import hashlib
import json
import logging
from collections.abc import AsyncIterator, Callable, Iterable
from datetime import UTC, datetime
from typing import Any
from urllib.parse import urlsplit, urlunsplit

from cs_agent.core.logging import log_event
from cs_agent.schemas import Attachment, PlatformEvent
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)


class QianniuConnector:
    """Capture and normalize buyer messages from an authenticated Qianniu page."""

    platform = "qianniu"
    _URL_MARKERS = (
        "message",
        "msg",
        "chat",
        "wangwang",
        "conversation",
        "session",
        "reception",
        "customer",
        "contact",
        "im/",
        "im.",
    )
    _TEXT_KEYS = (
        "content",
        "text",
        "messageText",
        "message_text",
        "contentText",
        "content_text",
        "body",
        "msgContent",
        "msg_content",
    )
    _EVENT_ID_KEYS = (
        "messageId",
        "message_id",
        "msgId",
        "msg_id",
        "idempotentId",
        "idempotent_id",
        "mid",
        "id",
    )
    _CONVERSATION_KEYS = (
        "conversationId",
        "conversation_id",
        "sessionId",
        "session_id",
        "chatId",
        "chat_id",
        "conversationUid",
        "conversation_uid",
        "peerId",
        "peer_id",
    )
    _BUYER_KEYS = (
        "buyerId",
        "buyer_id",
        "userId",
        "user_id",
        "uid",
        "memberId",
        "member_id",
        "senderId",
        "sender_id",
        "fromUid",
        "from_uid",
    )
    _SHOP_KEYS = ("shopId", "shop_id", "storeId", "store_id", "sellerId", "seller_id")
    _ORDER_KEYS = (
        "orderId",
        "order_id",
        "orderNo",
        "order_no",
        "orderSequenceNo",
        "order_sequence_no",
        "bizOrderId",
        "biz_order_id",
    )
    _ORDER_LIST_KEYS = ("orderIds", "order_ids", "orders")
    _PRODUCT_KEYS = ("productId", "product_id", "goodsId", "goods_id", "itemId", "item_id")
    _PRODUCT_LIST_KEYS = ("productIds", "product_ids", "goodsIds", "goods_ids", "items")
    _TIME_KEYS = ("occurredAt", "occurred_at", "timestamp", "time", "createTime", "createdAt", "sendTime")
    _SENDER_KEYS = ("sender", "from", "fromUser", "from_user", "user", "author")
    _SELLER_ROLES = {"seller", "merchant", "service", "agent", "assistant", "robot", "system", "客服", "商家"}

    def __init__(
        self,
        context: Any,
        store: SQLiteStore | None = None,
        *,
        shop_id: str = "qianniu-browser",
        tenant_id: str = "default",
    ) -> None:
        self.context = context
        self.store = store
        self.shop_id = shop_id
        self.tenant_id = tenant_id
        self._queue: asyncio.Queue[PlatformEvent | None] = asyncio.Queue()
        self._latest: dict[str, PlatformEvent] = {}
        self._seen_event_ids: set[str] = set()
        self._tasks: set[asyncio.Task[Any]] = set()
        self._websockets: dict[Any, Callable[..., Any]] = {}
        self._page_handlers: dict[Any, Callable[..., Any]] = {}
        self._response_handler = self._on_response
        self._page_handler = self._on_page
        self._attached = False
        self._closed = False

    async def start(self) -> None:
        """Attach observers to the authenticated browser context."""

        if self.context is None:
            raise RuntimeError("千牛浏览器上下文未创建")
        if self._attached:
            return
        self.context.on("response", self._response_handler)
        self.context.on("page", self._page_handler)
        for page in getattr(self.context, "pages", []):
            self._attach_page(page)
        self._attached = True

    async def events(self) -> AsyncIterator[PlatformEvent]:
        """Yield normalized events until the connector is closed."""

        while True:
            event = await self._queue.get()
            if event is None:
                return
            self._latest[event.conversation_id] = event
            yield event

    async def current_context(self, conversation_id: str) -> PlatformEvent | None:
        """Return the most recent event observed for one conversation."""

        return self._latest.get(conversation_id)

    async def close(self) -> None:
        """Detach browser observers and stop pending response/frame readers."""

        if self._closed:
            return
        self._closed = True
        if self.context is not None and self._attached:
            with contextlib.suppress(Exception):
                self.context.off("response", self._response_handler)
            with contextlib.suppress(Exception):
                self.context.off("page", self._page_handler)
        for page, handler in list(self._page_handlers.items()):
            with contextlib.suppress(Exception):
                page.off("websocket", handler)
        self._page_handlers.clear()
        for websocket, handler in list(self._websockets.items()):
            with contextlib.suppress(Exception):
                websocket.off("framereceived", handler)
        self._websockets.clear()
        for task in list(self._tasks):
            task.cancel()
        for task in list(self._tasks):
            with contextlib.suppress(asyncio.CancelledError):
                await task
        await self._queue.put(None)

    def _on_response(self, response: Any) -> None:
        if self._closed or not self._is_candidate_url(str(getattr(response, "url", ""))):
            return
        self._schedule(self._consume_response(response))

    def _on_page(self, page: Any) -> None:
        if not self._closed:
            self._attach_page(page)

    def _attach_page(self, page: Any) -> None:
        if page in self._page_handlers:
            return

        def on_websocket(websocket: Any) -> None:
            self._on_websocket(websocket)

        self._page_handlers[page] = on_websocket
        with contextlib.suppress(Exception):
            page.on("websocket", on_websocket)

    def _on_websocket(self, websocket: Any) -> None:
        if self._closed or not self._is_candidate_url(str(getattr(websocket, "url", ""))):
            return

        def on_frame(payload: Any) -> None:
            self._schedule(self._consume_payload(payload, str(websocket.url)))

        self._websockets[websocket] = on_frame
        with contextlib.suppress(Exception):
            websocket.on("framereceived", on_frame)

    async def _consume_response(self, response: Any) -> None:
        try:
            if hasattr(response, "ok") and not response.ok:
                return
            payload = await response.json()
        except Exception:  # noqa: BLE001 - third-party response bodies are unstable
            return
        await self._consume_payload(payload, str(getattr(response, "url", "")))

    async def _consume_payload(self, payload: Any, source_url: str) -> None:
        if self._closed:
            return
        if isinstance(payload, bytes):
            payload = payload.decode("utf-8", errors="ignore")
        if isinstance(payload, str):
            with contextlib.suppress(json.JSONDecodeError):
                payload = json.loads(payload)
        if not isinstance(payload, (dict, list)):
            return
        for event in self.normalize_payload(payload, source_url=source_url, shop_id=self.shop_id):
            event = event.model_copy(update={"payload": {**event.payload, "tenant_id": self.tenant_id}})
            if event.event_id in self._seen_event_ids:
                continue
            self._seen_event_ids.add(event.event_id)
            await self._queue.put(event)
            log_event(
                LOGGER,
                logging.INFO,
                "platform.event.normalized",
                platform=self.platform,
                event_id=event.event_id,
                conversation_id=event.conversation_id,
                source="qianniu_browser",
            )

    def _schedule(self, coroutine: Any) -> None:
        task = asyncio.create_task(coroutine)
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)

    @classmethod
    def normalize_payload(
        cls,
        payload: dict[str, Any] | list[Any],
        *,
        source_url: str = "",
        shop_id: str = "qianniu-browser",
        event_source: str = "qianniu_browser",
    ) -> list[PlatformEvent]:
        """Extract buyer-facing message records from a Qianniu payload.

        The parser accepts aliases seen in Taobao/Wangwang style payloads and
        ignores records that clearly originate from the seller or system. It
        is pure so captured payloads can be replayed in tests.
        """

        events: list[PlatformEvent] = []
        emitted: set[str] = set()
        for record in cls._message_records(payload):
            event = cls._record_to_event(record, source_url=source_url, shop_id=shop_id, event_source=event_source)
            if event is None or event.event_id in emitted:
                continue
            emitted.add(event.event_id)
            events.append(event)
        return events

    @classmethod
    def _message_records(cls, value: Any) -> Iterable[dict[str, Any]]:
        if isinstance(value, dict):
            if cls._looks_like_message(value):
                yield value
            for item in value.values():
                yield from cls._message_records(item)
        elif isinstance(value, list):
            for item in value:
                yield from cls._message_records(item)

    @classmethod
    def _looks_like_message(cls, record: dict[str, Any]) -> bool:
        keys = {str(key).lower() for key in record}
        has_text = any(key.lower() in keys for key in cls._TEXT_KEYS)
        has_identity = any(
            key.lower() in keys for key in (*cls._EVENT_ID_KEYS, *cls._CONVERSATION_KEYS, *cls._BUYER_KEYS)
        )
        has_event_marker = any(key in keys for key in ("message", "msg", "chat", "conversation", "im", "eventtype"))
        return has_text and (has_identity or has_event_marker)

    @classmethod
    def _record_to_event(
        cls,
        record: dict[str, Any],
        *,
        source_url: str,
        shop_id: str,
        event_source: str,
    ) -> PlatformEvent | None:
        sender = cls._first_dict(record, cls._SENDER_KEYS) or {}
        role = cls._text(cls._first(sender, ("role", "userType", "user_type", "senderType", "sender_type")))
        if role and role.lower() in cls._SELLER_ROLES:
            return None
        if cls._truthy(cls._first(sender, ("isSelf", "is_self", "self", "isSeller", "is_seller"))):
            return None

        content = cls._text(cls._first(record, cls._TEXT_KEYS))
        attachments = cls._attachments(record)
        order_ids = cls._values(record, cls._ORDER_KEYS, cls._ORDER_LIST_KEYS)
        product_ids = cls._values(record, cls._PRODUCT_KEYS, cls._PRODUCT_LIST_KEYS)
        if not content and not attachments and not order_ids and not product_ids:
            return None

        buyer_id = cls._text(cls._first(record, cls._BUYER_KEYS)) or cls._text(cls._first(sender, cls._BUYER_KEYS))
        conversation = cls._text(cls._first(record, cls._CONVERSATION_KEYS)) or buyer_id
        if not conversation:
            return None
        occurred_at = cls._datetime(cls._first(record, cls._TIME_KEYS)) or datetime.now(UTC)
        event_id = cls._text(cls._first(record, cls._EVENT_ID_KEYS))
        if not event_id:
            fingerprint = json.dumps(
                {
                    "conversation": conversation,
                    "content": content,
                    "orders": order_ids,
                    "products": product_ids,
                    "occurred_at": occurred_at.isoformat(),
                },
                ensure_ascii=False,
                sort_keys=True,
            )
            event_id = f"qianniu_{hashlib.sha256(fingerprint.encode('utf-8')).hexdigest()[:24]}"

        customer_profile: dict[str, str] = {}
        nickname = cls._text(cls._first(record, ("nickname", "nick", "buyerNick", "buyer_nick")))
        if nickname:
            customer_profile["nickname"] = nickname
        return PlatformEvent(
            event_id=f"qianniu:{event_id}",
            platform=cls.platform,
            shop_id=cls._text(cls._first(record, cls._SHOP_KEYS)) or shop_id,
            conversation_id=f"qianniu:{conversation}",
            event_type="message" if content else "attachment" if attachments else "order_update",
            occurred_at=occurred_at,
            buyer_id=buyer_id,
            order_ids=order_ids,
            product_ids=product_ids,
            message_text=content,
            attachments=attachments,
            payload={
                "source": event_source,
                "source_url": cls._safe_source_url(source_url),
                "message_type": cls._text(cls._first(record, ("type", "messageType", "message_type"))) or "message",
                "customer_profile": customer_profile,
            },
        )

    @classmethod
    def _attachments(cls, record: dict[str, Any]) -> list[Attachment]:
        raw = cls._first(record, ("attachments", "attachment", "images", "image"))
        items = raw if isinstance(raw, list) else [raw] if raw else []
        attachments: list[Attachment] = []
        for index, item in enumerate(items):
            if isinstance(item, dict):
                uri = cls._text(cls._first(item, ("url", "uri", "src", "downloadUrl", "download_url")))
                content_type = (
                    cls._text(cls._first(item, ("contentType", "content_type", "mimeType", "mime_type")))
                    or "application/octet-stream"
                )
                file_name = cls._text(cls._first(item, ("fileName", "file_name", "name")))
            else:
                uri = cls._text(item)
                content_type = "image/*"
                file_name = None
            if uri:
                attachments.append(
                    Attachment(
                        attachment_id=f"qianniu_attachment_{index}_{hashlib.sha1(uri.encode()).hexdigest()[:12]}",
                        content_type=content_type,
                        uri=uri,
                        file_name=file_name,
                    )
                )
        return attachments

    @classmethod
    def _values(cls, record: dict[str, Any], scalar_keys: Iterable[str], list_keys: Iterable[str]) -> list[str]:
        values: list[str] = []
        for key in (*scalar_keys, *list_keys):
            value = cls._first(record, (key,))
            candidates = value if isinstance(value, list) else [value]
            for candidate in candidates:
                if isinstance(candidate, dict):
                    candidate = cls._first(candidate, ("id", "value", "orderId", "order_id", "productId", "product_id"))
                text = cls._text(candidate)
                if text and text not in values:
                    values.append(text)
        return values

    @staticmethod
    def _first(record: dict[str, Any], keys: Iterable[str]) -> Any:
        for key in keys:
            if key in record and record[key] not in (None, ""):
                return record[key]
        lowered = {str(key).lower(): value for key, value in record.items()}
        for key in keys:
            if key.lower() in lowered and lowered[key.lower()] not in (None, ""):
                return lowered[key.lower()]
        return None

    @classmethod
    def _first_dict(cls, record: dict[str, Any], keys: Iterable[str]) -> dict[str, Any] | None:
        value = cls._first(record, keys)
        return value if isinstance(value, dict) else None

    @staticmethod
    def _text(value: Any) -> str | None:
        if isinstance(value, str):
            return value.strip() or None
        if isinstance(value, (int, float)) and not isinstance(value, bool):
            return str(value)
        if isinstance(value, dict):
            for key in ("text", "value", "content", "url", "id"):
                if key in value:
                    result = QianniuConnector._text(value[key])
                    if result:
                        return result
        return None

    @staticmethod
    def _truthy(value: Any) -> bool:
        if isinstance(value, str):
            return value.strip().lower() in {"1", "true", "yes", "seller", "merchant"}
        return bool(value)

    @staticmethod
    def _datetime(value: Any) -> datetime | None:
        if isinstance(value, (int, float)):
            seconds = float(value) / 1000 if value > 10_000_000_000 else float(value)
            with contextlib.suppress(OverflowError, OSError, ValueError):
                return datetime.fromtimestamp(seconds, tz=UTC)
        if isinstance(value, str):
            candidate = value.strip().replace("Z", "+00:00")
            with contextlib.suppress(ValueError):
                parsed = datetime.fromisoformat(candidate)
                return parsed.replace(tzinfo=parsed.tzinfo or UTC)
        return None

    @staticmethod
    def _safe_source_url(url: str) -> str:
        """Keep endpoint provenance without persisting query-string tokens."""

        if not url:
            return ""
        parts = urlsplit(url)
        return urlunsplit((parts.scheme, parts.netloc, parts.path, "", ""))

    @classmethod
    def _is_candidate_url(cls, url: str) -> bool:
        lowered = url.lower()
        if not any(host in lowered for host in ("taobao.com", "tmall.com", "alicdn.com", "alibaba.com")):
            return False
        if lowered.startswith(("ws://", "wss://")) or "work.taobao.com" in lowered:
            return True
        return any(marker in lowered for marker in cls._URL_MARKERS)
