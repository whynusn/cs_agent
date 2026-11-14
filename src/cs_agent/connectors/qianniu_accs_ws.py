"""ACCS H5 WebSocket adapter for the Qianniu web workbench.

The new Qianniu web workbench opens a second long-lived channel against the
ACCS H5 gateway (ws-msgacs.m.taobao.com). This module implements the
reverse-engineered frame protocol as a diagnostic adapter:

- token via the mtop API "mtop.alsc.saas.clogin.accs.getToken";
- WebSocket URL "wss://ws-msgacs.m.taobao.com/accs/auth?token=...";
- JSON frames with "type" in {REQ, RES, DATA, ACK} and "protocol" of
  {ACCS_H5, HEARTBEAT_ACCS_H5};
- DATA payloads are base64 (optionally gzip) encoded business JSON;
- every DATA frame must be answered with an ACK carrying its dataId.

Diagnostics only retain counters and structural shapes - never cookies,
tokens, or raw payloads.
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import gzip
import hashlib
import json
import logging
import os
import re
import time
import zlib
from collections.abc import AsyncIterator
from datetime import UTC, datetime
from typing import Any

import httpx
from websockets.asyncio.client import ClientConnection, connect

from cs_agent.connectors.qianniu import QianniuConnector
from cs_agent.connectors.qianniu_direct_ws import (
    TOKEN_RETRY,
    _base64_bytes,
    _cookie_header,
    _flatten_cookie_jar,
    _h5_sign,
)
from cs_agent.core.logging import log_event
from cs_agent.schemas import PlatformEvent

LOGGER = logging.getLogger(__name__)

ACCS_WS_HOST = os.getenv("CS_AGENT_QIANNIU_ACCS_HOST", "ws-msgacs.m.taobao.com")
ACCS_WS_URL = f"wss://{ACCS_WS_HOST}/accs/auth"
ACCS_TOKEN_API = os.getenv("CS_AGENT_QIANNIU_ACCS_TOKEN_API", "mtop.accs.auth.getH5Token")
ACCS_TOKEN_VERSION = os.getenv("CS_AGENT_QIANNIU_ACCS_TOKEN_VERSION", "1.0")
ACCS_APP_KEY = os.getenv("CS_AGENT_QIANNIU_ACCS_APP_KEY", "H5_4H5XJvZ2kce4N1")
ACCS_SERVICE_ID = os.getenv("CS_AGENT_QIANNIU_ACCS_SERVICE_ID", "alsc-applet-msgbox")
TOKEN_CALLBACK = "mtopjsonp5"
WS_ORIGIN = os.getenv("CS_AGENT_QIANNIU_ACCS_ORIGIN", "https://myseller.taobao.com")


class QianniuAccsWsError(RuntimeError):
    """An ACCS WebSocket setup or decoding failure."""

    def __init__(self, message: str, *, retryable: bool = False) -> None:
        super().__init__(message)
        self.retryable = retryable


def decompress_accs_payload(raw: bytes, compress_type: str | None) -> bytes:
    """Decode an ACCS data payload honoring its compressType."""

    if not compress_type or compress_type.upper() in {"", "COMMON", "NONE"}:
        return raw
    algorithm = compress_type.upper()
    if algorithm == "GZIP":
        try:
            return gzip.decompress(raw)
        except (zlib.error, ValueError):
            return raw
    for wbits in (47, 15, -15):
        try:
            return zlib.decompress(raw, wbits)
        except (zlib.error, ValueError):
            continue
    return raw


def decode_accs_data(frame: dict[str, Any]) -> tuple[Any | None, bytes | None, str | None]:
    """Decode one ACCS DATA frame payload.

    Returns (json_like_value, raw_bytes, error). Only derived structure is
    returned to callers; callers must not log the raw payload.
    """

    data = frame.get("data")
    if not isinstance(data, str) or not data:
        return None, None, "empty_data"
    try:
        raw = _base64_bytes(data)
    except (ValueError, base64.binascii.Error) as exc:
        return None, None, f"base64:{type(exc).__name__}"
    compressed = decompress_accs_payload(raw, frame.get("compressType"))
    try:
        text = compressed.decode("utf-8")
    except UnicodeDecodeError:
        text = compressed.decode("utf-8", errors="replace")
    try:
        return json.loads(text), compressed, None
    except json.JSONDecodeError:
        return None, compressed, "not_json"


def frame_shape(frame: dict[str, Any], decoded: Any = None) -> dict[str, Any]:
    """Return a payload-free structural view of an ACCS frame."""

    shape: dict[str, Any] = {
        "keys": sorted(str(key) for key in frame),
        "type": frame.get("type"),
        "protocol": frame.get("protocol"),
        "serviceId": frame.get("serviceId"),
        "err": frame.get("err"),
        "compressType": frame.get("compressType"),
        "data_length": len(frame["data"]) if isinstance(frame.get("data"), str) else 0,
        "ext_header_keys": sorted(frame["extHeader"]) if isinstance(frame.get("extHeader"), dict) else [],
    }
    if isinstance(decoded, (dict, list)):
        shape["decoded_type"] = type(decoded).__name__
        if isinstance(decoded, dict):
            shape["decoded_keys"] = sorted(str(key) for key in decoded)[:24]
    return shape


def extract_message_records(decoded: Any, *, service_id: str) -> list[dict[str, Any]]:
    """Best-effort extraction of chat-message records from ACCS business JSON.

    The exact msgbox schema is not publicly documented, so this walks the
    decoded object and collects dictionaries that look like chat messages.
    Records keep derived fields only.
    """

    records: list[dict[str, Any]] = []

    def walk(value: Any) -> None:
        if isinstance(value, dict):
            if _looks_like_message(value):
                records.append(_to_record(value, service_id=service_id))
            for item in value.values():
                walk(item)
        elif isinstance(value, list):
            for item in value:
                walk(item)

    walk(decoded)
    return records


def _looks_like_message(value: dict[str, Any]) -> bool:
    keys = {str(key).lower() for key in value}
    has_text = bool(keys & {"text", "content", "msgcontent", "messagecontent", "body"})
    has_sender = bool(keys & {"senderuid", "sender_id", "senderid", "fromuserid", "fromuid", "uid", "sender"})
    has_id = bool(keys & {"messageid", "msgid", "dataid"})
    return has_text and (has_sender or has_id)


def _to_record(value: dict[str, Any], *, service_id: str) -> dict[str, Any]:
    lowered = {str(key).lower(): item for key, item in value.items()}
    sender = lowered.get("sender") if isinstance(lowered.get("sender"), dict) else {}
    uid = (
        lowered.get("senderuid")
        or lowered.get("senderid")
        or lowered.get("fromuserid")
        or lowered.get("fromuid")
        or sender.get("uid")
        or "unknown"
    )
    uid = str(uid).split("@", 1)[0]
    text_value = lowered.get("text")
    if isinstance(text_value, dict):
        text_value = text_value.get("text") or text_value.get("content")
    if text_value is None:
        text_value = lowered.get("content") or lowered.get("msgcontent") or lowered.get("messagecontent")
    if isinstance(text_value, dict):
        text_value = text_value.get("text")
    if not isinstance(text_value, str):
        text_value = json.dumps(text_value, ensure_ascii=False) if text_value is not None else None
    occurred = lowered.get("time") or lowered.get("timestamp") or lowered.get("msgtime") or lowered.get("createtime")
    conversation = lowered.get("cid") or lowered.get("conversationid") or lowered.get("sessionid") or f"accs-{service_id}"
    occurred_at = datetime.now(UTC)
    if isinstance(occurred, (int, float)) and occurred > 0:
        ts = float(occurred)
        if ts < 100_000_000_000:
            ts *= 1000
        with contextlib.suppress(ValueError, OverflowError, OSError):
            occurred_at = datetime.fromtimestamp(ts / 1000, tz=UTC)
    message_id = lowered.get("messageid") or lowered.get("msgid") or lowered.get("dataid")
    if not message_id:
        fingerprint = f"{service_id}:{conversation}:{occurred}:{uid}:{text_value}"
        message_id = hashlib.sha1(fingerprint.encode("utf-8", errors="ignore")).hexdigest()[:24]
    return {
        "messageId": str(message_id),
        "conversationId": str(conversation),
        "sender": {"uid": uid, "role": "buyer"},
        "content": text_value,
        "nickname": str(lowered.get("nickname") or lowered.get("sendernick") or uid),
        "occurredAt": occurred_at.isoformat(),
    }


class QianniuAccsWsConnector:
    """Diagnostics-first ACCS H5 channel adapter for the Qianniu workbench."""

    platform = "qianniu"

    def __init__(
        self,
        context: Any,
        *,
        shop_id: str = "qianniu-accs-ws",
        tenant_id: str = "default",
        http_timeout: float = 12.0,
        initial_cookies: dict[str, str] | None = None,
    ) -> None:
        self.context = context
        self._initial_cookies = dict(initial_cookies or {})
        self.shop_id = shop_id
        self.tenant_id = tenant_id
        self.http_timeout = http_timeout
        self._queue: asyncio.Queue[PlatformEvent | None] = asyncio.Queue()
        self._websocket: ClientConnection | None = None
        self._http: httpx.AsyncClient | None = None
        self._receive_task: asyncio.Task[Any] | None = None
        self._heartbeat_watch_task: asyncio.Task[Any] | None = None
        self._ready_event = asyncio.Event()
        self._ready_error: str | None = None
        self._closed = False
        self._token = ""
        self._cookies: dict[str, str] = {}
        self._proxy = os.getenv("CS_AGENT_QIANNIU_PROXY") or None
        self.frames_received = 0
        self.frames_sent = 0
        self.data_frames = 0
        self.acks_sent = 0
        self.heartbeat_acks = 0
        self.res_frames = 0
        self.error_frames = 0
        self.decoded_payloads = 0
        self.msgbox_frames = 0
        self.events_emitted = 0
        self.last_frame_shape: dict[str, Any] | None = None
        self.type_counts: dict[str, int] = {}
        self.service_counts: dict[str, int] = {}

    async def start(self) -> None:
        """Fetch an ACCS token with browser cookies and open the channel."""

        if self.context is None and not self._initial_cookies:
            raise QianniuAccsWsError("千牛浏览器上下文未创建")
        await self._load_browser_cookies()
        try:
            self._token = await self._get_accs_token()
            headers = {
                "Cookie": _cookie_header(self._cookies),
                "Origin": WS_ORIGIN,
                "User-Agent": (
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
                    "(KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36"
                ),
                "Accept-Language": "zh-CN,zh;q=0.9",
            }
            self._websocket = await connect(
                f"{ACCS_WS_URL}?token={self._token}",
                additional_headers=headers,
                open_timeout=self.http_timeout,
                ping_interval=None,
                max_size=10**7,
                compression=None,
                proxy=self._proxy,
            )
            self._receive_task = asyncio.create_task(self._receive_loop())
            self._heartbeat_watch_task = asyncio.create_task(self._heartbeat_watch())
            try:
                await asyncio.wait_for(self._ready_event.wait(), timeout=self.http_timeout)
            except TimeoutError as exc:
                raise QianniuAccsWsError("ACCS 通道建立后未收到任何下行帧", retryable=True) from exc
            if self._ready_error:
                raise QianniuAccsWsError(self._ready_error, retryable=True)
        except Exception as exc:  # noqa: BLE001 - third-party protocol is unstable
            await self.close()
            if isinstance(exc, QianniuAccsWsError):
                raise
            raise QianniuAccsWsError(f"ACCS WebSocket 建连失败: {type(exc).__name__}", retryable=True) from exc

    async def events(self) -> AsyncIterator[PlatformEvent]:
        """Yield normalized buyer events decoded from ACCS DATA frames."""

        while True:
            event = await self._queue.get()
            if event is None:
                return
            yield event

    def diagnostics(self) -> dict[str, object]:
        """Return safe counters and frame shapes without tokens or payloads."""

        return {
            "host": ACCS_WS_HOST,
            "service_id": ACCS_SERVICE_ID,
            "token_acquired": bool(self._token),
            "frames_received": self.frames_received,
            "frames_sent": self.frames_sent,
            "data_frames": self.data_frames,
            "acks_sent": self.acks_sent,
            "heartbeat_acks": self.heartbeat_acks,
            "res_frames": self.res_frames,
            "error_frames": self.error_frames,
            "decoded_payloads": self.decoded_payloads,
            "msgbox_frames": self.msgbox_frames,
            "events_emitted": self.events_emitted,
            "type_counts": dict(sorted(self.type_counts.items())),
            "service_counts": dict(sorted(self.service_counts.items())),
            "last_frame_shape": self.last_frame_shape,
        }

    async def close(self) -> None:
        """Stop the ACCS socket and release the private HTTP client."""

        if self._closed:
            return
        self._closed = True
        for task in (self._receive_task, self._heartbeat_watch_task):
            if task is not None and not task.done():
                task.cancel()
        for task in (self._receive_task, self._heartbeat_watch_task):
            if task is not None:
                with contextlib.suppress(asyncio.CancelledError):
                    await task
        if self._websocket is not None:
            with contextlib.suppress(Exception, asyncio.TimeoutError, TimeoutError):
                await asyncio.wait_for(self._websocket.close(), timeout=3)
        if self._http is not None:
            with contextlib.suppress(Exception, asyncio.TimeoutError, TimeoutError):
                await asyncio.wait_for(self._http.aclose(), timeout=3)
        await self._queue.put(None)

    async def _load_browser_cookies(self) -> None:
        if self._http is None:
            self._http = httpx.AsyncClient(timeout=self.http_timeout, trust_env=False, proxy=self._proxy)
        if self._initial_cookies:
            for name, value in self._initial_cookies.items():
                self._http.cookies.set(name, value, domain=".taobao.com", path="/")
            self._cookies = dict(self._initial_cookies)
            return
        raw_cookies = await self.context.cookies()
        for item in raw_cookies:
            name = item.get("name")
            value = item.get("value")
            if not name or value is None:
                continue
            domain = str(item.get("domain") or "")
            path = str(item.get("path") or "/")
            if domain:
                self._http.cookies.set(str(name), str(value), domain=domain, path=path)
            else:
                self._http.cookies.set(str(name), str(value), path=path)
        self._cookies = _flatten_cookie_jar(self._http)

    async def _get_accs_token(self) -> str:
        """Request the ACCS H5 token through the mtop JSONP gateway.

        Retries with a refreshed mtop token cookie, mirroring the direct
        channel behavior: mtop answers token-expiry errors with a fresh
        _m_h5_tk cookie, so the signed request must be recomputed.
        """

        assert self._http is not None
        last_error: QianniuAccsWsError | None = None
        for _attempt in range(1, 4):
            token_cookie = ""
            for cookie in self._http.cookies.jar:
                if cookie.name == "_m_h5_tk" and _host_matches(str(cookie.domain), "h5api.m.taobao.com"):
                    token_cookie = str(cookie.value)
                    break
            token = token_cookie.split("_", 1)[0] if token_cookie else ""
            timestamp = str(int(time.time()) * 1000)
            data = json.dumps({"appKey": ACCS_APP_KEY}, ensure_ascii=False, separators=(",", ":"))
            params = {
                "jsv": "2.7.0",
                "appKey": "12574478",
                "t": timestamp,
                "sign": _h5_sign(timestamp, token, data),
                "api": ACCS_TOKEN_API,
                "v": ACCS_TOKEN_VERSION,
                "preventFallback": "true",
                "type": "jsonp",
                "dataType": "jsonp",
                "callback": TOKEN_CALLBACK,
                "data": data,
            }
            try:
                response = await self._http.get(
                    "https://h5api.m.taobao.com/h5/" + ACCS_TOKEN_API + "/" + ACCS_TOKEN_VERSION + "/",
                    params=params,
                    headers={
                        "Accept": "*/*",
                        "Referer": WS_ORIGIN,
                        "User-Agent": (
                            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
                            "(KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36"
                        ),
                    },
                )
                response.raise_for_status()
            except httpx.HTTPError as exc:
                raise QianniuAccsWsError(f"ACCS token 请求失败: {type(exc).__name__}", retryable=True) from exc
            match = re.search(r"^[^(]+\((.*)\)\s*$", response.text, flags=re.DOTALL)
            if not match:
                raise QianniuAccsWsError("ACCS token 接口返回格式无法解析", retryable=True)
            try:
                payload = json.loads(match.group(1))
            except json.JSONDecodeError as exc:
                raise QianniuAccsWsError("ACCS token 接口返回不是 JSON", retryable=True) from exc
            data_section = payload.get("data") if isinstance(payload.get("data"), dict) else {}
            result = data_section.get("result") if isinstance(data_section.get("result"), dict) else {}
            accs_token = (
                result.get("accessToken")
                or result.get("token")
                or data_section.get("accessToken")
                or data_section.get("token")
            )
            if accs_token:
                return str(accs_token)
            ret = payload.get("ret")
            reason = "; ".join(str(item) for item in ret[:2]) if isinstance(ret, list) else "unknown"
            last_error = QianniuAccsWsError(f"ACCS token 未返回（{reason[:160]}）", retryable=True)
            if not TOKEN_RETRY.search(reason):
                raise last_error
        raise last_error or QianniuAccsWsError("ACCS token 获取失败", retryable=True)

    async def _send(self, payload: dict[str, Any]) -> None:
        if self._websocket is None:
            return
        await self._websocket.send(json.dumps(payload, ensure_ascii=False, separators=(",", ":")))
        self.frames_sent += 1

    async def _ack_data(self, frame: dict[str, Any]) -> None:
        await self._send(
            {
                "type": "ACK",
                "protocol": "ACCS_H5",
                "dataId": frame.get("dataId", ""),
                "serviceId": frame.get("serviceId", ""),
                "target": frame.get("source", "") or "",
                "source": frame.get("serviceId", ""),
            }
        )
        self.acks_sent += 1

    async def _heartbeat_watch(self) -> None:
        # The ACCS server drives the heartbeat; we only keep a liveness marker.
        while not self._closed:
            await asyncio.sleep(15)

    async def _receive_loop(self) -> None:
        if self._websocket is None:
            return
        try:
            async for raw in self._websocket:
                self.frames_received += 1
                if isinstance(raw, bytes):
                    raw = raw.decode("utf-8", errors="ignore")
                if not isinstance(raw, str):
                    continue
                with contextlib.suppress(json.JSONDecodeError):
                    frame = json.loads(raw)
                    if isinstance(frame, dict):
                        await self._consume_frame(frame)
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # noqa: BLE001 - diagnostics adapter must stay quiet
            if not self._ready_event.is_set():
                self._ready_error = f"ACCS 连接在首帧前断开（{type(exc).__name__}）"
                self._ready_event.set()
            log_event(
                LOGGER,
                logging.WARNING,
                "platform.accs_ws.receive_failed",
                platform=self.platform,
                error_type=type(exc).__name__,
            )
        finally:
            if not self._ready_event.is_set():
                self._ready_error = "ACCS 连接在首帧前关闭"
                self._ready_event.set()
            if not self._closed:
                await self._queue.put(None)

    async def _consume_frame(self, frame: dict[str, Any]) -> None:
        protocol = str(frame.get("protocol") or "")
        frame_type = str(frame.get("type") or "")
        service_id = str(frame.get("serviceId") or "")
        self.type_counts[frame_type or "unknown"] = self.type_counts.get(frame_type or "unknown", 0) + 1
        if service_id:
            self.service_counts[service_id] = self.service_counts.get(service_id, 0) + 1
        if protocol == "HEARTBEAT_ACCS_H5":
            await self._send({"type": "ACK", "protocol": "HEARTBEAT_ACCS_H5", "data": ""})
            self.heartbeat_acks += 1
            if not self._ready_event.is_set():
                self._ready_event.set()
            return
        if frame_type == "RES":
            self.res_frames += 1
            if str(frame.get("err")) == "1":
                self.error_frames += 1
            if not self._ready_event.is_set():
                self._ready_event.set()
            return
        if frame_type != "DATA":
            if not self._ready_event.is_set():
                self._ready_event.set()
            return
        self.data_frames += 1
        if service_id == ACCS_SERVICE_ID:
            self.msgbox_frames += 1
        await self._ack_data(frame)
        decoded, _raw, error = decode_accs_data(frame)
        if error:
            self.last_frame_shape = frame_shape(frame)
            log_event(
                LOGGER,
                logging.WARNING,
                "platform.accs_ws.decode_failed",
                platform=self.platform,
                error=error,
                service_id=service_id[:64],
            )
            return
        self.decoded_payloads += 1
        self.last_frame_shape = frame_shape(frame, decoded)
        if not self._ready_event.is_set():
            self._ready_event.set()
        records = extract_message_records(decoded, service_id=service_id or ACCS_SERVICE_ID)
        if not records:
            return
        events = QianniuConnector.normalize_payload(
            {"messages": records},
            source_url=f"wss://{ACCS_WS_HOST}/accs/auth",
            shop_id=self.shop_id,
            event_source="qianniu_accs_ws",
        )
        for event in events:
            event = event.model_copy(update={"payload": {**event.payload, "tenant_id": self.tenant_id}})
            self.events_emitted += 1
            await self._queue.put(event)
            log_event(
                LOGGER,
                logging.INFO,
                "platform.event.normalized",
                platform=self.platform,
                event_id=event.event_id,
                conversation_id=event.conversation_id,
                source="qianniu_accs_ws",
            )


def _host_matches(domain: str, host: str) -> bool:
    normalized = domain.lstrip(".").lower()
    return host.lower() == normalized or host.lower().endswith(f".{normalized}")
