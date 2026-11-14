"""Official TOP API adapters used by the Qianniu connector."""

from __future__ import annotations

import asyncio
import contextlib
import hashlib
import json
import logging
from collections.abc import AsyncIterator
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from typing import Any

import httpx

from cs_agent.connectors.protocols import FactRequest, FactSnapshot
from cs_agent.connectors.qianniu import QianniuConnector
from cs_agent.connectors.taobao_top import TaobaoTopClient, TopApiError
from cs_agent.core.logging import log_event
from cs_agent.schemas import PlatformEvent
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)
MESSAGE_GET = "taobao.jindoucloud.message.get"
MESSAGE_OFFLINE = "taobao.tpn.message.offline"
MESSAGE_SEND = "taobao.jindoucloud.message.send"
ORDER_QUERY = "taobao.qianniu.sellerorder.buyer.query"
RECEPTION_DETAIL = "taobao.qianniu.airisland.reception.detail.get"


class QianniuSendUnavailable(RuntimeError):
    """The documented workbench notification API is not enabled for sending."""


@dataclass(frozen=True, slots=True)
class QianniuMessageWindow:
    messages: list[Any]
    start_modified: str | None
    end_modified: str | None


def _response_root(payload: dict[str, Any], method: str) -> dict[str, Any]:
    expected = f"{method.removeprefix('taobao.').replace('.', '_')}_response"
    root = payload.get(expected)
    if isinstance(root, dict):
        return root
    for key, value in payload.items():
        if str(key).endswith("_response") and isinstance(value, dict):
            return value
    return payload


def _as_list(value: Any) -> list[Any]:
    if value is None:
        return []
    if isinstance(value, list):
        return value
    if isinstance(value, dict) and isinstance(value.get("string"), list):
        return value["string"]
    return [value]


def _nested(value: Any, *keys: str) -> Any:
    current = value
    for key in keys:
        if not isinstance(current, dict):
            return None
        current = current.get(key)
    return current


class QianniuOpenApi:
    """Typed calls for the documented Qianniu message and order APIs."""

    def __init__(self, client: TaobaoTopClient) -> None:
        self.client = client

    async def get_messages(
        self,
        *,
        topic: str = "item",
        start_modified: str | None = None,
        end_modified: str | None = None,
        number: int = 200,
        version: int = 1,
        status_name_list: tuple[str, ...] = (),
    ) -> QianniuMessageWindow:
        payload = {
            "topic": topic,
            "start_modified": start_modified,
            "end_modified": end_modified,
            "number": min(number, 200),
            "version": version,
            "client_info": "platform=pc&v=cs-agent",
            "status_name_list": list(status_name_list) or None,
        }
        return self._message_window(await self.client.call(MESSAGE_GET, payload), MESSAGE_GET)

    async def get_offline_messages(
        self,
        *,
        topic: str = "item",
        start_modified: str | None = None,
        end_modified: str | None = None,
        number: int = 200,
        version: int = 1,
    ) -> QianniuMessageWindow:
        payload = {
            "topic": topic,
            "start_modified": start_modified,
            "end_modified": end_modified,
            "number": min(number, 200),
            "version": version,
            "client_info": "platform=pc&v=cs-agent",
        }
        return self._message_window(await self.client.call(MESSAGE_OFFLINE, payload), MESSAGE_OFFLINE)

    async def query_buyer_orders(
        self,
        buyer_nicks: tuple[str, ...],
        *,
        start_time: str,
        end_time: str,
    ) -> list[dict[str, Any]]:
        if not buyer_nicks:
            return []
        payload = await self.client.call(
            ORDER_QUERY,
            {
                "buyer_nick_list": ",".join(buyer_nicks[:100]),
                "start_time_str": start_time,
                "end_time_str": end_time,
                "client_info": "platform=pc&v=cs-agent",
            },
        )
        root = _response_root(payload, ORDER_QUERY)
        return [item for item in _as_list(_nested(root, "trade_order_list", "trade_order")) if isinstance(item, dict)]

    async def query_reception_orders(
        self,
        buyer_nicks: tuple[str, ...],
        seller_nick: str,
    ) -> list[dict[str, Any]]:
        if not buyer_nicks or not seller_nick:
            return []
        payload = await self.client.call(
            RECEPTION_DETAIL,
            {
                "reception_trade_query": {
                    "buyer_nicks": list(buyer_nicks),
                    "seller_nick": seller_nick,
                }
            },
        )
        root = _response_root(payload, RECEPTION_DETAIL)
        items = _nested(root, "result", "datas", "data") or _nested(root, "datas", "data")
        return [item for item in _as_list(items) if isinstance(item, dict)]

    async def send_workbench_message(self, messages: list[dict[str, Any]]) -> dict[str, Any]:
        """Keep the documented internal-debug API behind an explicit hard stop."""

        raise QianniuSendUnavailable(
            "taobao.jindoucloud.message.send 当前官方文档标注为内部调试接口，暂不启用；它也不是买家旺旺回复接口"
        )

    @staticmethod
    def normalize_window(window: QianniuMessageWindow) -> list[PlatformEvent]:
        events: list[PlatformEvent] = []
        for raw in window.messages:
            payload: Any = raw
            if isinstance(raw, str):
                with contextlib.suppress(json.JSONDecodeError):
                    payload = json.loads(raw)
            if isinstance(payload, (dict, list)):
                events.extend(QianniuConnector.normalize_payload(payload, source_url="taobao-top-api"))
        return events

    @staticmethod
    def _message_window(payload: dict[str, Any], method: str) -> QianniuMessageWindow:
        root = _response_root(payload, method)
        return QianniuMessageWindow(
            messages=_as_list(root.get("messages")),
            start_modified=str(root["start_modified"]) if root.get("start_modified") else None,
            end_modified=str(root["end_modified"]) if root.get("end_modified") else None,
        )


class QianniuOrderFactProvider:
    """FactProvider backed by the official buyer-order query API."""

    name = "qianniu_orders"

    def __init__(self, api: QianniuOpenApi, *, lookback_days: int = 30) -> None:
        self.api = api
        self.lookback_days = lookback_days

    async def fetch(self, request: FactRequest) -> FactSnapshot:
        now = datetime.now(UTC)
        orders = await self.api.query_buyer_orders(
            request.buyer_nicks,
            start_time=(now - timedelta(days=self.lookback_days)).strftime("%Y-%m-%d %H:%M:%S"),
            end_time=now.strftime("%Y-%m-%d %H:%M:%S"),
        )
        requested = set(request.order_ids)
        if requested:
            orders = [item for item in orders if str(item.get("order_id", "")) in requested]
        raw = json.dumps(orders, ensure_ascii=False, sort_keys=True, default=str)
        return FactSnapshot(
            provider=self.name,
            version=hashlib.sha256(raw.encode()).hexdigest()[:16],
            fetched_at=now.isoformat(),
            values={"orders": orders, "buyer_nicks": list(request.buyer_nicks)},
            stale=False,
        )


class QianniuApiConnector:
    """Polling connector for official message/offline-message APIs."""

    platform = "qianniu"

    def __init__(
        self,
        api: QianniuOpenApi,
        *,
        topic: str = "item",
        poll_interval: float = 5.0,
        initial_cursor: str | None = None,
        store: SQLiteStore | None = None,
        cursor_key: str = "qianniu.api.cursor",
    ) -> None:
        self.api = api
        self.topic = topic
        self.poll_interval = max(1.0, poll_interval)
        self._store = store
        self._cursor_key = cursor_key
        self._cursor = initial_cursor or (store.get_setting(cursor_key, "") if store else None)
        self._stop = asyncio.Event()
        self._latest: dict[str, PlatformEvent] = {}
        self.order_facts = QianniuOrderFactProvider(api)

    async def start(self) -> None:
        """Compatibility hook shared with the browser connector."""

    async def events(self) -> AsyncIterator[PlatformEvent]:
        backoff = self.poll_interval
        while not self._stop.is_set():
            try:
                window = await self.api.get_offline_messages(
                    topic=self.topic,
                    start_modified=self._cursor,
                    number=200,
                )
                for event in self.api.normalize_window(window):
                    self._latest[event.conversation_id] = event
                    yield event
                if window.end_modified and window.end_modified != self._cursor:
                    self._cursor = window.end_modified
                    if self._store is not None:
                        self._store.set_setting(self._cursor_key, self._cursor)
                backoff = self.poll_interval
            except asyncio.CancelledError:
                raise
            except (TopApiError, httpx.HTTPError) as exc:
                backoff = min(backoff * 2, 60.0)
                log_event(
                    LOGGER,
                    logging.WARNING,
                    "platform.api.poll_failed",
                    platform=self.platform,
                    error_type=type(exc).__name__,
                )
            with contextlib.suppress(TimeoutError):
                await asyncio.wait_for(self._stop.wait(), timeout=backoff)

    async def current_context(self, conversation_id: str) -> PlatformEvent | None:
        return self._latest.get(conversation_id)

    async def close(self) -> None:
        self._stop.set()
        await self.api.client.close()
