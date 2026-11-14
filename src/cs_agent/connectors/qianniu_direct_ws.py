"""Experimental direct Taobao IM WebSocket connector.

This transport follows the reverse-engineered DingTalk IMPaaS protocol used by
the Taobao/Qianniu web clients: reuse an authenticated browser cookie jar to
obtain an H5 access token, register on the IM WebSocket ("/reg"), complete the
sync handshake ("/r/SyncStatus/getState" -> "/r/SyncStatus/ackDiff"),
acknowledge server frames, and normalize sync-pushed messages. A pull-based
fallback (conversation list + per-conversation history) keeps working even when
the push pipeline stays silent. It intentionally does not log cookies, tokens,
or raw message payloads.
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import hashlib
import json
import logging
import os
import re
import secrets
import struct
import time
import uuid
from collections.abc import AsyncIterator
from datetime import UTC, datetime
from typing import Any
from urllib.parse import unquote

import httpx
import msgpack
from websockets.asyncio.client import ClientConnection, connect

from cs_agent.connectors.qianniu import QianniuConnector
from cs_agent.core.logging import log_event
from cs_agent.schemas import PlatformEvent

LOGGER = logging.getLogger(__name__)
DIRECT_WS_URL = "wss://wss-cntaobao.dingtalk.com/"
TOKEN_URL = "https://h5api.m.taobao.com/h5/mtop.taobao.login.token.get.h5/2.0/"
H5_APP_KEY = "12574478"
IM_APP_KEY = "3ce2dacdc7c0c43ad7bc7f9bc7d7a1b8"
TOKEN_CALLBACK = "mtopjsonp3"
TOKEN_USER_AGENT = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36"
)
WS_USER_AGENT = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36"
)
SEC_CH_UA = '"Chromium";v="146", "Not-A.Brand";v="24", "Google Chrome";v="146"'
IM_USER_AGENT = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36 "
    "DingTalk(2.1.5) OS(Windows/10) Browser(Chrome/146) "
    "DingWeb/2.1.5 IMPaaS DingWeb/2.1.5"
)
TOKEN_RETRY = re.compile(r"令牌过期|令牌为空|FAIL_SYS_TOKEN_EXOIRED|FAIL_SYS_TOKEN_EMPTY", re.IGNORECASE)
SESSION_EXPIRED = re.compile(r"SESSION_EXPIRED|FAIL_SYS_SESSION|NOT_LOGIN|ERR_SID_INVALID|Session过期", re.IGNORECASE)
MAX_TOKEN_ATTEMPTS = 3

# lwp routes observed in the IMPaaS web clients (goofish-client / TaoBaoApis).
LWP_REG = "/reg"
LWP_HEARTBEAT = "/!"
LWP_SYNC_STATE = "/r/SyncStatus/getState"
LWP_SYNC_ACK = "/r/SyncStatus/ackDiff"
LWP_CONVERSATION_LIST = "/r/Conversation/listNewestPagination"
LWP_USER_MESSAGES = "/r/MessageManager/listUserMessages"
LWP_MESSAGE_SEND = "/r/MessageSend/sendByReceiverScope"
LWP_PUSH_ROUTES = {"/s/vulcan", "/s/sync"}
HISTORY_CURSOR_MAX = 9007199254740991  # 2^53-1, matches the upstream client.


class QianniuDirectWsError(RuntimeError):
    """A direct IM WebSocket setup or decoding failure."""

    def __init__(self, message: str, *, retryable: bool = False) -> None:
        super().__init__(message)
        self.retryable = retryable


def _cookie_header(cookies: dict[str, str]) -> str:
    return "; ".join(f"{key}={value}" for key, value in cookies.items())


def _cookie_domain_matches(host: str, domain: str) -> bool:
    normalized = domain.lstrip(".").lower()
    return host.lower() == normalized or host.lower().endswith(f".{normalized}")


def _cookie_value_for_host(client: httpx.AsyncClient, name: str, host: str) -> str:
    """Choose the most specific cookie for a host without flattening domains."""

    candidates: list[tuple[int, int, str]] = []
    for cookie in client.cookies.jar:
        if cookie.name != name or not _cookie_domain_matches(host, cookie.domain):
            continue
        candidates.append((len(cookie.domain), len(cookie.path or "/"), str(cookie.value)))
    if candidates:
        candidates.sort(reverse=True)
        return candidates[0][2]
    return ""


def _flatten_cookie_jar(client: httpx.AsyncClient) -> dict[str, str]:
    """Return the same last-write-wins view used by the upstream client."""

    return {str(cookie.name): str(cookie.value) for cookie in client.cookies.jar}


def _device_id() -> str:
    """Generate the device-id shape used by the open-source IM client."""

    return f"{uuid.uuid4().hex.upper()}-{int(time.time() * 1000)}"


def _mid() -> str:
    # Matches the upstream JS: <0..999 random><milliseconds> 0.
    return f"{secrets.randbelow(1000)}{int(time.time() * 1000)} 0"


def _h5_sign(timestamp: str, token: str, data: str) -> str:
    return hashlib.md5(f"{token}&{timestamp}&{H5_APP_KEY}&{data}".encode()).hexdigest()


def _extract_jsonp(text: str) -> dict[str, Any]:
    match = re.search(r"^[^(]+\((.*)\)\s*$", text, flags=re.DOTALL)
    if not match:
        raise QianniuDirectWsError("千牛 token 接口返回格式无法解析")
    try:
        payload = json.loads(match.group(1))
    except json.JSONDecodeError as exc:
        raise QianniuDirectWsError("千牛 token 接口返回不是 JSON") from exc
    if not isinstance(payload, dict):
        raise QianniuDirectWsError("千牛 token 接口返回结构无效")
    return payload


def _extract_access_token(payload: dict[str, Any]) -> str:
    result = payload.get("data", {}).get("result", {}) if isinstance(payload.get("data"), dict) else {}
    token = result.get("accessToken") if isinstance(result, dict) else None
    if not token:
        ret = payload.get("ret")
        reason = "; ".join(str(item) for item in ret[:2]) if isinstance(ret, list) else "unknown"
        raise QianniuDirectWsError(
            f"千牛登录态未返回 IM accessToken（{reason[:160]}）",
            retryable=bool(SESSION_EXPIRED.search(reason) or TOKEN_RETRY.search(reason) or reason == "unknown"),
        )
    return str(token)


class _MessagePackError(ValueError):
    """Invalid or unsupported MessagePack data."""


class _MessagePackDecoder:
    def __init__(self, data: bytes, *, max_depth: int = 32, max_items: int = 10000) -> None:
        self.data = data
        self.position = 0
        self.max_depth = max_depth
        self.max_items = max_items

    def decode(self, *, require_eof: bool = False) -> Any:
        value = self._unpack(0)
        if require_eof and self.position != len(self.data):
            raise _MessagePackError("MessagePack data has trailing bytes")
        return value

    def _read(self, size: int) -> bytes:
        end = self.position + size
        if size < 0 or end > len(self.data):
            raise _MessagePackError("MessagePack data is truncated")
        value = self.data[self.position:end]
        self.position = end
        return value

    def _unpack(self, depth: int) -> Any:
        if depth > self.max_depth:
            raise _MessagePackError("MessagePack nesting is too deep")
        token = self._read(1)[0]
        if token <= 0x7F:
            return token
        if token >= 0xE0:
            return token - 0x100
        if 0xA0 <= token <= 0xBF:
            return self._read(token & 0x1F).decode("utf-8", errors="replace")
        if 0x90 <= token <= 0x9F:
            return self._array(token & 0x0F, depth)
        if 0x80 <= token <= 0x8F:
            return self._map(token & 0x0F, depth)
        if token == 0xC0:
            return None
        if token == 0xC2:
            return False
        if token == 0xC3:
            return True
        if token == 0xCA:
            return struct.unpack(">f", self._read(4))[0]
        if token == 0xCB:
            return struct.unpack(">d", self._read(8))[0]
        if token == 0xCC:
            return self._read(1)[0]
        if token == 0xCD:
            return struct.unpack(">H", self._read(2))[0]
        if token == 0xCE:
            return struct.unpack(">I", self._read(4))[0]
        if token == 0xCF:
            return struct.unpack(">Q", self._read(8))[0]
        if token == 0xD0:
            return struct.unpack(">b", self._read(1))[0]
        if token == 0xD1:
            return struct.unpack(">h", self._read(2))[0]
        if token == 0xD2:
            return struct.unpack(">i", self._read(4))[0]
        if token == 0xD3:
            return struct.unpack(">q", self._read(8))[0]
        if token in {0xC4, 0xC5, 0xC6}:
            width = {0xC4: 1, 0xC5: 2, 0xC6: 4}[token]
            return self._read(self._length(width))
        if token in {0xD9, 0xDA, 0xDB}:
            width = {0xD9: 1, 0xDA: 2, 0xDB: 4}[token]
            return self._read(self._length(width)).decode("utf-8", errors="replace")
        if token in {0xDC, 0xDD}:
            width = 2 if token == 0xDC else 4
            return self._array(self._length(width), depth)
        if token in {0xDE, 0xDF}:
            width = 2 if token == 0xDE else 4
            return self._map(self._length(width), depth)
        if token in {0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xC7, 0xC8, 0xC9}:
            if token < 0xC7:
                size = {0xD4: 1, 0xD5: 2, 0xD6: 4, 0xD7: 8, 0xD8: 16}[token]
            else:
                size = self._length({0xC7: 1, 0xC8: 2, 0xC9: 4}[token])
            self._read(1)
            return self._read(size)
        raise _MessagePackError(f"Unsupported MessagePack token: {token}")

    def _length(self, width: int) -> int:
        if width == 1:
            value = self._read(1)[0]
        elif width == 2:
            value = struct.unpack(">H", self._read(2))[0]
        else:
            value = struct.unpack(">I", self._read(4))[0]
        if value > self.max_items:
            raise _MessagePackError("MessagePack collection is too large")
        return value

    def _array(self, size: int, depth: int) -> list[Any]:
        if size > self.max_items:
            raise _MessagePackError("MessagePack collection is too large")
        return [self._unpack(depth + 1) for _ in range(size)]

    def _map(self, size: int, depth: int) -> dict[Any, Any]:
        if size > self.max_items:
            raise _MessagePackError("MessagePack collection is too large")
        result: dict[Any, Any] = {}
        for _ in range(size):
            key = self._unpack(depth + 1)
            value = self._unpack(depth + 1)
            if isinstance(key, (str, int, float, bool, type(None), bytes)):
                result[str(key) if not isinstance(key, str) else key] = value
        return result


def _normalize_messagepack_value(value: Any) -> Any:
    """Match the upstream decoder's mapsAsObjects behavior for numeric keys."""

    if isinstance(value, dict):
        return {str(key): _normalize_messagepack_value(item) for key, item in value.items()}
    if isinstance(value, list):
        return [_normalize_messagepack_value(item) for item in value]
    return value


def _base64_bytes(value: str) -> bytes:
    """Decode standard or base64url data the way the upstream JS does."""

    encoded = re.sub(r"\s", "", value)
    encoded = encoded.replace("-", "+").replace("_", "/")
    encoded = re.sub(r"[^A-Za-z0-9+/=]", "", encoded)
    if not encoded or len(encoded) % 4 == 1:
        raise ValueError("not base64-like data")
    encoded += "=" * (-len(encoded) % 4)
    return base64.b64decode(encoded, validate=True)


def _decode_messagepack_values(value: str, *, max_values: int = 64) -> list[Any]:
    """Decode every MessagePack object packed into one sync item.

    The upstream web client uses msgpackr's unpackMultiple: a single base64
    data blob can contain several back-to-back MessagePack objects, so we must
    keep unpacking until the buffer is exhausted instead of stopping at the
    first object.
    """

    try:
        raw = _base64_bytes(value)
    except (ValueError, base64.binascii.Error):
        return []
    values: list[Any] = []
    try:
        unpacker = msgpack.Unpacker(raw=False, strict_map_key=False, max_buffer_size=10**7)
        unpacker.feed(raw)
        for decoded in unpacker:
            values.append(_normalize_messagepack_value(decoded))
            if len(values) >= max_values:
                break
        return values
    except Exception:  # noqa: BLE001 - fallback handles protocol variants
        pass
    decoder = _MessagePackDecoder(raw)
    while decoder.position < len(raw) and len(values) < max_values:
        try:
            decoded = decoder.decode()
        except (ValueError, struct.error):
            break
        values.append(_normalize_messagepack_value(decoded))
    return values


def _decode_messagepack(value: str) -> dict[str, Any] | list[Any] | None:
    """Decode the first MessagePack object of a sync item (compat helper)."""

    values = _decode_messagepack_values(value)
    if not values:
        return None
    first = values[0]
    if not isinstance(first, (dict, list)):
        return None
    return first


def decode_sync_frames(frame: dict[str, Any]) -> list[dict[str, Any] | list[Any]]:
    """Decode every JSON or Base64-encoded MessagePack item in a sync push."""

    body = frame.get("body")
    if not isinstance(body, dict):
        return []
    package = body.get("syncPushPackage")
    if not isinstance(package, dict):
        return []
    items = package.get("data")
    if not isinstance(items, list):
        return []
    payloads: list[dict[str, Any] | list[Any]] = []
    for item in items:
        if not isinstance(item, dict):
            continue
        data = item.get("data")
        if isinstance(data, (dict, list)):
            payloads.append(data)
            continue
        if not isinstance(data, str):
            continue
        with contextlib.suppress(json.JSONDecodeError):
            decoded = json.loads(data)
            if isinstance(decoded, (dict, list)):
                payloads.append(decoded)
                continue
        for decoded in _decode_messagepack_values(data):
            if isinstance(decoded, (dict, list)):
                payloads.append(decoded)
    return payloads


def decode_sync_frame(frame: dict[str, Any]) -> dict[str, Any] | list[Any] | None:
    """Return the first decoded sync-push item for backwards compatibility."""

    payloads = decode_sync_frames(frame)
    return payloads[0] if payloads else None


def _nested_text(value: Any, *keys: str) -> str | None:
    current = value
    for key in keys:
        if not isinstance(current, dict):
            return None
        current = current.get(key)
    if isinstance(current, (bytes, bytearray)):
        try:
            current = bytes(current).decode("utf-8")
        except UnicodeDecodeError:
            return None
    if isinstance(current, str) and current.strip():
        return current.strip()
    if isinstance(current, (int, float)) and not isinstance(current, bool):
        return str(current)
    return None


def _stable_message_id(payload: dict[str, Any]) -> str:
    raw = json.dumps(payload, ensure_ascii=False, sort_keys=True, separators=(",", ":"), default=str)
    return f"direct_{hashlib.sha256(raw.encode()).hexdigest()[:24]}"


def _sync_frame_shape(frame: dict[str, Any]) -> dict[str, Any]:
    """Return payload-free structural diagnostics for an undecoded sync frame."""

    def value_shape(value: Any) -> Any:
        if isinstance(value, dict):
            return {str(key): value_shape(item) for key, item in value.items()}
        if isinstance(value, list):
            return {"type": "list", "length": len(value), "items": [value_shape(item) for item in value[:5]]}
        if isinstance(value, str):
            return {
                "type": "string",
                "length": len(value),
                "base64_like": bool(re.fullmatch(r"[A-Za-z0-9+/=\s]+", value)),
                "json_like": value.lstrip()[:1] in {"{", "["},
            }
        if isinstance(value, (bytes, bytearray)):
            return {"type": "bytes", "length": len(value)}
        return {"type": type(value).__name__}

    body = frame.get("body") if isinstance(frame.get("body"), dict) else {}
    package = body.get("syncPushPackage") if isinstance(body.get("syncPushPackage"), dict) else {}
    return {
        "top_level_keys": sorted(str(key) for key in frame),
        "lwp": frame.get("lwp") if isinstance(frame.get("lwp"), str) else None,
        "code": frame.get("code") if isinstance(frame.get("code"), int) else None,
        "body_keys": sorted(str(key) for key in body),
        "package_keys": sorted(str(key) for key in package),
        "package": value_shape(package),
    }


def _decode_taobao_nick(raw: str) -> str:
    """Decode the escaped form used by Taobao's _nk_ cookie."""

    decoded = unquote(raw)
    return re.sub(r"\\u([0-9a-fA-F]{4})", lambda match: chr(int(match.group(1), 16)), decoded)


def _message_time(value: Any) -> datetime:
    if isinstance(value, bool) or not isinstance(value, (int, float, str)):
        return datetime.now(UTC)
    try:
        timestamp = float(value)
    except ValueError:
        return datetime.now(UTC)
    if timestamp <= 0:
        return datetime.now(UTC)
    if timestamp < 100_000_000_000:
        timestamp *= 1000
    return datetime.fromtimestamp(timestamp / 1000, tz=UTC)


def _custom_message_data(value: Any) -> dict[str, Any] | None:
    if isinstance(value, dict):
        return value
    if not isinstance(value, str) or not value:
        return None
    candidates = [value]
    with contextlib.suppress(ValueError, UnicodeDecodeError):
        candidates.append(base64.b64decode(value, validate=True).decode("utf-8"))
    for candidate in candidates:
        try:
            decoded = json.loads(candidate)
        except json.JSONDecodeError:
            continue
        if isinstance(decoded, dict):
            return decoded
    return None


def normalize_direct_payload(
    payload: dict[str, Any] | list[Any],
    *,
    own_nick: str = "",
    own_id: str = "",
    shop_id: str = "qianniu-direct-ws",
    source_url: str = DIRECT_WS_URL,
) -> list[PlatformEvent]:
    """Normalize the nested message shape used by the direct IM protocol."""

    if not isinstance(payload, dict) or not isinstance(payload.get("1"), dict):
        return QianniuConnector.normalize_payload(
            payload,
            source_url=source_url,
            shop_id=shop_id,
            event_source="qianniu_direct_ws",
        )

    message = payload["1"]
    sender_uid = _nested_text(message, "1", "1")
    conversation_id = _nested_text(message, "2")
    sender_nick = _nested_text(message, "10", "sender_nick")
    content = message.get("6") if isinstance(message.get("6"), dict) else {}
    text = _nested_text(content, "2", "1")
    attachments: list[dict[str, Any]] = []
    custom = content.get("3") if isinstance(content.get("3"), dict) else None
    if custom is not None:
        custom_data = _custom_message_data(custom.get("5"))
        custom_url = _nested_text(custom_data, "url") if custom_data else None
        if custom_url and (_nested_text(custom, "4") == "7" or _nested_text(custom_data, "fileId")):
            suffix = _nested_text(custom_data, "suffix") or "*"
            attachments.append({"url": custom_url, "contentType": f"image/{suffix}"})
        else:
            card_text = _nested_text(custom, "2")
            if not card_text and custom_data is not None:
                card_text = _nested_text(custom_data, "title")
            text = text or card_text

    if not sender_uid or not conversation_id or (not text and not attachments):
        return []
    sender_uid = sender_uid.split("@", 1)[0]
    if own_id and sender_uid == own_id:
        return []
    if sender_nick and own_nick:
        sender_nick_body = sender_nick.lower().removeprefix("cntaobao")
        own_nick_variants = {own_nick.lower(), _decode_taobao_nick(own_nick).lower()}
        if sender_nick_body in own_nick_variants:
            return []

    message_id = _nested_text(message, "3") or _stable_message_id(payload)
    nickname = sender_nick or sender_uid
    if nickname.startswith("cntaobao"):
        nickname = nickname[len("cntaobao"):]
    record = {
        "messageId": message_id,
        "conversationId": conversation_id,
        "sender": {"uid": sender_uid, "role": "buyer"},
        "content": text,
        "nickname": nickname,
        "occurredAt": _message_time(message.get("5")).isoformat(),
    }
    if attachments:
        record["attachments"] = attachments
    return QianniuConnector.normalize_payload(
        {"messages": [record]},
        source_url=source_url,
        shop_id=shop_id,
        event_source="qianniu_direct_ws",
    )


def normalize_history_body(body: dict[str, Any], cid: str) -> list[dict[str, Any]]:
    """Convert listUserMessages history into normalized message records.

    History records keep the platform message id so repeated pulls stay
    idempotent, and they carry enough fields for QianniuConnector to rebuild
    buyer events without touching raw payloads again.
    """

    records: list[dict[str, Any]] = []
    items = body.get("userMessageModels")
    if not isinstance(items, list):
        return records
    for item in reversed(items):
        if not isinstance(item, dict):
            continue
        message = item.get("message") if isinstance(item.get("message"), dict) else {}
        sender = message.get("sender") if isinstance(message.get("sender"), dict) else {}
        extension = message.get("extension") if isinstance(message.get("extension"), dict) else {}
        content = message.get("content") if isinstance(message.get("content"), dict) else {}
        uid = str(sender.get("uid") or extension.get("senderUserId") or "").split("@", 1)[0]
        if not uid:
            continue
        text: str | None = None
        attachments: list[dict[str, Any]] = []
        content_type = content.get("contentType")
        if content_type == 1:
            raw_text = content.get("text")
            if isinstance(raw_text, dict):
                text = _nested_text(raw_text, "text") or _nested_text(raw_text, "1")
            elif isinstance(raw_text, str):
                text = raw_text
        elif content_type == 101:
            custom = content.get("custom") if isinstance(content.get("custom"), dict) else {}
            custom_data = _custom_message_data(custom.get("data"))
            if custom_data:
                url = _nested_text(custom_data, "url")
                if url:
                    suffix = _nested_text(custom_data, "suffix") or "*"
                    attachments.append({"url": url, "contentType": f"image/{suffix}"})
                else:
                    text = _nested_text(custom_data, "title") or _nested_text(custom_data, "text")
        nickname = str(extension.get("sender_nick") or uid)
        if nickname.startswith("cntaobao"):
            nickname = nickname[len("cntaobao"):]
        occurred = message.get("createAt") or message.get("time") or message.get("timestamp")
        fingerprint = f"{cid}:{occurred}:{uid}:{text}"
        record: dict[str, Any] = {
            "messageId": str(
                message.get("messageId")
                or message.get("msgId")
                or hashlib.sha1(fingerprint.encode("utf-8", errors="ignore")).hexdigest()[:24]
            ),
            "conversationId": cid,
            "sender": {"uid": uid, "role": "buyer"},
            "content": text,
            "nickname": nickname,
            "createTime": occurred if isinstance(occurred, (int, float)) else None,
        }
        if attachments:
            record["attachments"] = attachments
        records.append(record)
    return records


class QianniuDirectWsConnector:
    """Read buyer messages from the direct Taobao IM WebSocket."""

    platform = "qianniu"

    def __init__(
        self,
        context: Any,
        *,
        shop_id: str = "qianniu-direct-ws",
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
        self._latest: dict[str, PlatformEvent] = {}
        self._seen: set[str] = set()
        self._websocket: ClientConnection | None = None
        self._http: httpx.AsyncClient | None = None
        self._receive_task: asyncio.Task[Any] | None = None
        self._heartbeat_task: asyncio.Task[Any] | None = None
        self._poll_task: asyncio.Task[Any] | None = None
        self._ready_event = asyncio.Event()
        self._ready_error: str | None = None
        self._register_mid = ""
        self._closed = False
        self._own_nick = ""
        self._own_id = ""
        self._cookies: dict[str, str] = {}
        self._device_id_value = _device_id()
        self._pending: dict[str, asyncio.Future[dict[str, Any]]] = {}
        self._proxy = os.getenv("CS_AGENT_QIANNIU_PROXY") or None
        self.frames_received = 0
        self.sync_frames_received = 0
        self.payloads_decoded = 0
        self.push_events = 0
        self.pull_events = 0
        self.conversations_listed = 0
        self.history_messages_pulled = 0
        self.encrypted_frames = 0
        self.last_frame_lwp: str | None = None
        self.last_sync_frame_shape: dict[str, Any] | None = None
        self.last_sync_state_shape: dict[str, Any] | None = None
        self.lwp_counts: dict[str, int] = {}
        poll_env = os.getenv("CS_AGENT_QIANNIU_POLL_INTERVAL")
        # Polling is the push-independent fallback: enabled by default so a
        # silent sync pipeline still yields buyer messages. Set the env to 0
        # to disable it explicitly.
        try:
            self.poll_interval = float(poll_env) if poll_env else 8.0
        except ValueError:
            self.poll_interval = 8.0

    async def start(self) -> None:
        """Authenticate the direct socket using the browser's cookie jar."""

        if self.context is None and not self._initial_cookies:
            raise QianniuDirectWsError("千牛浏览器上下文未创建")
        try:
            await self._load_browser_cookies()
            self._own_nick = self._cookies.get("_nk_", "")
            self._own_id = self._cookies.get("unb", "")
            token = await self._get_access_token()
        except QianniuDirectWsError:
            await self.close()
            raise
        except Exception as exc:  # noqa: BLE001 - browser context may be gone
            await self.close()
            raise QianniuDirectWsError(
                f"千牛浏览器登录态读取失败: {type(exc).__name__}", retryable=True
            ) from exc
        headers = {
            "Cookie": _cookie_header(self._cookies),
            "Pragma": "no-cache",
            "Cache-Control": "no-cache",
            "Accept-Encoding": "gzip, deflate, br, zstd",
            "Accept-Language": "zh-CN,zh;q=0.9",
            "Origin": "https://www.cntaobao.com",
            "User-Agent": WS_USER_AGENT,
        }
        try:
            self._websocket = await connect(
                DIRECT_WS_URL,
                additional_headers=headers,
                open_timeout=self.http_timeout,
                ping_interval=None,
                max_size=10**7,
                compression=None,
                proxy=self._proxy,
            )
            self._receive_task = asyncio.create_task(self._receive_loop())
            self._heartbeat_task = asyncio.create_task(self._heartbeat_loop())
            register_mid = _mid()
            register_future = self._register_pending(register_mid)
            await self._send_register(token, register_mid)
            register_response = await self._wait_pending(register_future, self.http_timeout)
            code = register_response.get("code")
            if isinstance(code, int) and code not in {0, 200}:
                raise QianniuDirectWsError(
                    f"千牛 IM 注册被服务端拒绝（code={code}{self._frame_reason(register_response)}）",
                    retryable=True,
                )
            await self._sync_handshake()
            if self.poll_interval > 0:
                self._poll_task = asyncio.create_task(self._poll_loop())
        except Exception as exc:  # noqa: BLE001 - third-party protocol is unstable
            await self.close()
            if isinstance(exc, QianniuDirectWsError):
                raise
            raise QianniuDirectWsError(f"千牛直连 WebSocket 建连失败: {type(exc).__name__}", retryable=True) from exc

    async def events(self) -> AsyncIterator[PlatformEvent]:
        """Yield normalized buyer events from the direct socket."""

        while True:
            event = await self._queue.get()
            if event is None:
                return
            self._latest[event.conversation_id] = event
            yield event

    async def current_context(self, conversation_id: str) -> PlatformEvent | None:
        """Return the latest event for a conversation."""

        return self._latest.get(conversation_id)

    async def list_conversations(self, limit: int = 30) -> list[dict[str, Any]]:
        """Pull the newest conversations via the IMPaaS conversation route."""

        mid = _mid()
        future = self._register_pending(mid)
        await self._send(
            {
                "lwp": LWP_CONVERSATION_LIST,
                "headers": {"mid": mid},
                "body": [int(time.time() * 1000), limit],
            }
        )
        response = await self._wait_pending(future, self.http_timeout)
        body = response.get("body") if isinstance(response.get("body"), dict) else {}
        conversations: list[dict[str, Any]] = []
        for conv in body.get("userConvs") or []:
            if not isinstance(conv, dict):
                continue
            single = conv.get("singleChatUserConversation") if isinstance(conv.get("singleChatUserConversation"), dict) else {}
            info = single.get("singleChatConversation") if isinstance(single.get("singleChatConversation"), dict) else {}
            last_message = single.get("lastMessage") if isinstance(single.get("lastMessage"), dict) else {}
            last = last_message.get("message") if isinstance(last_message.get("message"), dict) else {}
            cid = str(info.get("cid") or last.get("cid") or "")
            if not cid:
                continue
            extension = info.get("extension") if isinstance(info.get("extension"), dict) else {}
            conversations.append(
                {
                    "cid": cid,
                    "pairFirst": info.get("pairFirst"),
                    "pairSecond": info.get("pairSecond"),
                    "modifyTime": single.get("modifyTime"),
                    "redPoint": single.get("redPoint"),
                    "itemTitle": extension.get("itemTitle"),
                    "lastMessageId": last.get("messageId"),
                }
            )
        self.conversations_listed += len(conversations)
        return conversations

    async def list_user_messages(
        self, cid: str, *, cursor: int = HISTORY_CURSOR_MAX, count: int = 20
    ) -> dict[str, Any]:
        """Pull one conversation's history via the IMPaaS message route."""

        target = cid if cid.endswith("@cntaobao") else f"{cid}@cntaobao"
        mid = _mid()
        future = self._register_pending(mid)
        await self._send(
            {
                "lwp": LWP_USER_MESSAGES,
                "headers": {"mid": mid},
                "body": [target, False, cursor, count, False],
            }
        )
        response = await self._wait_pending(future, self.http_timeout)
        body = response.get("body") if isinstance(response.get("body"), dict) else {}
        self.history_messages_pulled += len(body.get("userMessageModels") or [])
        return body

    async def _poll_loop(self) -> None:
        """Pull conversations and history as a push-independent fallback."""

        known_cids: list[str] = []
        while not self._closed:
            try:
                conversations = await self.list_conversations()
                if conversations:
                    known_cids = [item["cid"] for item in conversations]
                for cid in known_cids:
                    if self._closed:
                        return
                    body = await self.list_user_messages(cid)
                    await self._emit_history(cid, body)
            except asyncio.CancelledError:
                raise
            except Exception as exc:  # noqa: BLE001 - polling must survive transient failures
                if self._closed:
                    return
                log_event(
                    LOGGER,
                    logging.WARNING,
                    "platform.direct_ws.poll_failed",
                    platform=self.platform,
                    error_type=type(exc).__name__,
                )
            if self._closed:
                return
            await asyncio.sleep(self.poll_interval)

    async def _emit_history(self, cid: str, body: dict[str, Any]) -> None:
        records = normalize_history_body(body, cid)
        if not records:
            return
        events = QianniuConnector.normalize_payload(
            {"messages": records},
            source_url=DIRECT_WS_URL,
            shop_id=self.shop_id,
            event_source="qianniu_direct_ws_history",
        )
        for event in events:
            event = event.model_copy(update={"payload": {**event.payload, "tenant_id": self.tenant_id}})
            if event.event_id in self._seen:
                continue
            sender_uid = str(event.buyer_id or "")
            if self._own_id and sender_uid == self._own_id:
                continue
            nickname = str((event.payload.get("customer_profile") or {}).get("nickname") or "")
            if self._own_nick and nickname and nickname.lower() in {
                self._own_nick.lower(),
                _decode_taobao_nick(self._own_nick).lower(),
            }:
                continue
            self._seen.add(event.event_id)
            self.pull_events += 1
            await self._queue.put(event)
            log_event(
                LOGGER,
                logging.INFO,
                "platform.event.normalized",
                platform=self.platform,
                event_id=event.event_id,
                conversation_id=event.conversation_id,
                source="qianniu_direct_ws_history",
            )

    def diagnostics(self) -> dict[str, object]:
        """Return safe connection counters without cookies, tokens, or payloads."""

        return {
            "proxy": self._proxy,
            "frames_received": self.frames_received,
            "sync_frames_received": self.sync_frames_received,
            "payloads_decoded": self.payloads_decoded,
            "encrypted_frames": self.encrypted_frames,
            "push_events": self.push_events,
            "pull_events": self.pull_events,
            "conversations_listed": self.conversations_listed,
            "history_messages_pulled": self.history_messages_pulled,
            "poll_interval": self.poll_interval,
            "last_frame_lwp": self.last_frame_lwp,
            "lwp_counts": dict(sorted(self.lwp_counts.items())),
            "last_sync_frame_shape": self.last_sync_frame_shape,
            "last_sync_state_shape": self.last_sync_state_shape,
        }

    async def close(self) -> None:
        """Stop the socket and release the private HTTP client."""

        if self._closed:
            return
        self._closed = True
        for task in (self._receive_task, self._heartbeat_task, self._poll_task):
            if task is not None and not task.done():
                task.cancel()
        for task in (self._receive_task, self._heartbeat_task, self._poll_task):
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

    async def _get_access_token(self) -> str:
        if self._http is None:
            await self._load_browser_cookies()
        assert self._http is not None
        for attempt in range(1, MAX_TOKEN_ATTEMPTS + 1):
            token_cookie = _cookie_value_for_host(self._http, "_m_h5_tk", "h5api.m.taobao.com")
            token = token_cookie.split("_", 1)[0] if token_cookie else ""
            # Match the upstream client: mtop timestamps are second precision.
            timestamp = str(int(time.time()) * 1000)
            data = json.dumps(
                {
                    "domain": "cntaobao",
                    "deviceId": self._device_id_value,
                    "locale": "zh_CN",
                    "imAppKey": IM_APP_KEY,
                },
                ensure_ascii=False,
                separators=(",", ":"),
            )
            params = {
                "jsv": "2.7.0",
                "appKey": H5_APP_KEY,
                "t": timestamp,
                "sign": _h5_sign(timestamp, token, data),
                "api": "mtop.taobao.login.token.get.h5",
                "v": "2.0",
                "preventFallback": "true",
                "type": "jsonp",
                "dataType": "jsonp",
                "callback": TOKEN_CALLBACK,
                "data": data,
            }
            try:
                response = await self._http.get(
                    TOKEN_URL,
                    params=params,
                    headers={
                        "Accept": "*/*",
                        "Accept-Language": "en,zh-CN;q=0.9,zh;q=0.8,zh-TW;q=0.7,ja;q=0.6",
                        "Cache-Control": "no-cache",
                        "Pragma": "no-cache",
                        "Referer": "https://market.m.taobao.com/",
                        "Sec-CH-UA": SEC_CH_UA,
                        "Sec-CH-UA-Mobile": "?0",
                        "Sec-CH-UA-Platform": '"Windows"',
                        "Sec-Fetch-Dest": "script",
                        "Sec-Fetch-Mode": "no-cors",
                        "Sec-Fetch-Site": "same-site",
                        "User-Agent": TOKEN_USER_AGENT,
                    },
                )
                response.raise_for_status()
            except httpx.HTTPError as exc:
                raise QianniuDirectWsError(f"千牛 IM token 请求失败: {type(exc).__name__}", retryable=True) from exc
            self._cookies = _flatten_cookie_jar(self._http)
            payload = _extract_jsonp(response.text)
            try:
                return _extract_access_token(payload)
            except QianniuDirectWsError as exc:
                ret = payload.get("ret")
                reason = "; ".join(str(item) for item in ret[:2]) if isinstance(ret, list) else ""
                if attempt < MAX_TOKEN_ATTEMPTS and TOKEN_RETRY.search(reason):
                    continue
                raise exc
        raise QianniuDirectWsError("千牛 IM token 获取失败", retryable=True)

    async def _load_browser_cookies(self) -> None:
        """Import cookies into a domain-aware HTTP cookie jar.

        Prefers the snapshot captured from the first successful login so
        reconnects keep working after the visible browser is retired.
        """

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

    async def _send_register(self, token: str, mid: str | None = None) -> None:
        register_mid = mid or _mid()
        self._register_mid = register_mid
        await self._send(
            {
                "lwp": LWP_REG,
                "headers": {
                    "cache-header": "app-key token ua wv",
                    "app-key": IM_APP_KEY,
                    "token": token,
                    "ua": IM_USER_AGENT,
                    "dt": "j",
                    "wv": "im:3,au:3,sy:6",
                    "sync": "0,0;0;0;",
                    "did": self._device_id_value,
                    "mid": register_mid,
                },
            }
        )

    async def _sync_handshake(self) -> None:
        """Complete the sync handshake: getState then echo ackDiff.

        The web clients must call getState after registering and confirm the
        returned cursor via ackDiff; skipping the echo leaves the server
        believing the client is already up to date and it will not push the
        sync diff.
        """

        state_items: list[dict[str, Any]] | None = None
        try:
            mid = _mid()
            future = self._register_pending(mid)
            # No topic filter: chat messages may live on channels other than
            # "sync" (e.g. vulcan), and we must ack every cursor the server
            # tracks so it starts streaming the diffs for all of them.
            await self._send({"lwp": LWP_SYNC_STATE, "headers": {"mid": mid}, "body": []})
            response = await self._wait_pending(future, self.http_timeout)
            body = response.get("body")
            if isinstance(body, dict):
                state_items = [body]
            elif isinstance(body, list):
                state_items = [item for item in body if isinstance(item, dict)]
            self.last_sync_state_shape = _sync_state_shape(body)
            channels = [
                f"{item.get('pipeline')}/{item.get('channel')}/{item.get('topic')}"
                for item in state_items
                if isinstance(item, dict)
            ]
            log_event(
                LOGGER,
                logging.INFO,
                "platform.direct_ws.sync_channels",
                platform=self.platform,
                channels=",".join(channels[:12]),
            )
        except (TimeoutError, QianniuDirectWsError):
            state_items = None
        if state_items:
            ack_items: list[dict[str, Any]] = []
            for item in state_items:
                entry = dict(item)
                entry.setdefault("tooLong2Tag", "PNM,1")
                ack_items.append(entry)
            await self._send({"lwp": LWP_SYNC_ACK, "headers": {"mid": _mid()}, "body": ack_items})
        else:
            await self._send_sync_ack()

    async def _send_sync_ack(self) -> None:
        now_ms = int(time.time() * 1000)
        await self._send(
            {
                "lwp": LWP_SYNC_ACK,
                "headers": {"mid": _mid()},
                "body": [
                    {
                        "pipeline": "sync",
                        "tooLong2Tag": "PNM,1",
                        "channel": "sync",
                        "topic": "sync",
                        "highPts": 0,
                        "pts": now_ms * 1000,
                        "seq": 0,
                        "timestamp": now_ms,
                    }
                ],
            }
        )

    def _register_pending(self, mid: str) -> asyncio.Future[dict[str, Any]] | None:
        """Register the response future before the request frame is sent.

        Registering first removes the race where the server answer arrives
        before the caller starts waiting for it.
        """

        if not mid:
            return None
        future: asyncio.Future[dict[str, Any]] = asyncio.get_running_loop().create_future()
        self._pending[mid] = future
        return future

    async def _wait_pending(self, future: asyncio.Future[dict[str, Any]] | None, timeout: float) -> dict[str, Any]:
        if future is None:
            raise QianniuDirectWsError("缺少请求 mid，无法等待响应")
        try:
            return await asyncio.wait_for(future, timeout=timeout)
        except TimeoutError as exc:
            raise QianniuDirectWsError("千牛 IM 响应等待超时", retryable=True) from exc
        finally:
            for key, item in list(self._pending.items()):
                if item is future:
                    self._pending.pop(key, None)

    async def _wait_response(self, mid: str, timeout: float) -> dict[str, Any]:
        """Await the server response frame that carries the request mid."""

        future = self._register_pending(mid)
        return await self._wait_pending(future, timeout)

    @staticmethod
    def _frame_reason(frame: dict[str, Any]) -> str:
        body = frame.get("body")
        if isinstance(body, dict):
            for key in ("reason", "message", "msg", "errorMsg"):
                value = body.get(key)
                if value:
                    return f"，原因：{str(value)[:120]}"
        return ""

    async def _send(self, payload: dict[str, Any]) -> None:
        if self._websocket is None:
            raise QianniuDirectWsError("千牛直连 WebSocket 尚未建立")
        await self._websocket.send(json.dumps(payload, ensure_ascii=False, separators=(",", ":")))

    async def _heartbeat_loop(self) -> None:
        while not self._closed:
            await self._send({"lwp": LWP_HEARTBEAT, "headers": {"mid": _mid()}})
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
                        self._count_frame(frame)
                        await self._ack(frame)
                        if self._resolve_pending(frame):
                            continue
                        self._mark_ready(frame)
                        await self._consume_frame(frame)
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # noqa: BLE001 - third-party protocol is unstable
            if not self._ready_event.is_set():
                self._ready_error = f"千牛 IM 连接在注册前断开（{type(exc).__name__}）"
                self._ready_event.set()
            log_event(
                LOGGER,
                logging.WARNING,
                "platform.direct_ws.receive_failed",
                platform=self.platform,
                error_type=type(exc).__name__,
            )
        finally:
            if not self._ready_event.is_set():
                self._ready_error = "千牛 IM 连接在注册前关闭"
                self._ready_event.set()
            if not self._closed:
                await self._queue.put(None)

    def _count_frame(self, frame: dict[str, Any]) -> None:
        lwp = frame.get("lwp")
        if isinstance(lwp, str) and lwp:
            self.last_frame_lwp = lwp
            self.lwp_counts[lwp] = self.lwp_counts.get(lwp, 0) + 1
        body = frame.get("body")
        if isinstance(body, dict) and "syncPushPackage" in body:
            self.sync_frames_received += 1

    def _resolve_pending(self, frame: dict[str, Any]) -> bool:
        headers = frame.get("headers")
        mid = headers.get("mid") if isinstance(headers, dict) else None
        if not isinstance(mid, str) or mid not in self._pending:
            return False
        future = self._pending.pop(mid)
        if not future.done():
            future.set_result(frame)
        return True

    def _mark_ready(self, frame: dict[str, Any]) -> None:
        """Resolve registration only from the registration response or sync push."""

        if self._ready_event.is_set():
            return
        if frame.get("lwp") in LWP_PUSH_ROUTES:
            self._ready_event.set()
            return
        headers = frame.get("headers")
        if not isinstance(headers, dict) or str(headers.get("mid", "")) != self._register_mid:
            return
        code = frame.get("code")
        if isinstance(code, int) and code not in {0, 200}:
            self._ready_error = f"千牛 IM 注册被服务端拒绝（code={code}{self._frame_reason(frame)}）"
        self._ready_event.set()

    async def _ack(self, frame: dict[str, Any]) -> None:
        headers = frame.get("headers")
        if not isinstance(headers, dict):
            return
        ack_headers = {"mid": headers.get("mid", _mid()), "sid": headers.get("sid", "")}
        for key in ("app-key", "ua", "dt"):
            if key in headers:
                ack_headers[key] = headers[key]
        await self._send({"code": 200, "headers": ack_headers})

    @staticmethod
    def _payload_shape(payload: Any, depth: int = 0) -> Any:
        """Structure-only view of a decoded push payload (no values kept)."""

        if depth >= 4:
            return "..."
        if isinstance(payload, dict):
            return {
                str(key)[:24]: QianniuDirectWsConnector._payload_shape(value, depth + 1)
                for key, value in list(payload.items())[:14]
            }
        if isinstance(payload, list):
            return {
                "__list_len__": len(payload),
                "__item0__": QianniuDirectWsConnector._payload_shape(payload[0], depth + 1) if payload else None,
            }
        if isinstance(payload, (bytes, bytearray)):
            return f"bytes[{len(payload)}]"
        return type(payload).__name__

    async def _consume_frame(self, frame: dict[str, Any]) -> None:
        payloads = decode_sync_frames(frame)
        self.payloads_decoded += len(payloads)
        for payload in payloads:
            self.last_payload_shapes = (
                [self._payload_shape(payload)] + list(getattr(self, "last_payload_shapes", []) or [])
            )[:6]
        if not payloads:
            body = frame.get("body")
            if isinstance(body, dict) and "syncPushPackage" in body:
                self.last_sync_frame_shape = _sync_frame_shape(frame)
                self.encrypted_frames += 1
                if self.encrypted_frames == 1:
                    log_event(
                        LOGGER,
                        logging.WARNING,
                        "platform.direct_ws.encrypted_frame",
                        platform=self.platform,
                    )
            return
        for payload in payloads:
            events = normalize_direct_payload(
                payload,
                own_nick=self._own_nick,
                own_id=self._own_id,
                shop_id=self.shop_id,
                source_url=DIRECT_WS_URL,
            )
            for event in events:
                event = event.model_copy(update={"payload": {**event.payload, "tenant_id": self.tenant_id}})
                if event.event_id in self._seen:
                    continue
                self._seen.add(event.event_id)
                self.push_events += 1
                await self._queue.put(event)
                log_event(
                    LOGGER,
                    logging.INFO,
                    "platform.event.normalized",
                    platform=self.platform,
                    event_id=event.event_id,
                    conversation_id=event.conversation_id,
                    source="qianniu_direct_ws",
                )


def _sync_state_shape(body: Any) -> dict[str, Any] | None:
    """Return a payload-free view of the getState response for diagnostics."""

    if isinstance(body, dict):
        items = [body]
    elif isinstance(body, list):
        items = [item for item in body if isinstance(item, dict)]
    else:
        return None
    shapes = []
    for item in items:
        shapes.append(
            {
                "keys": sorted(str(key) for key in item),
                "pipeline": item.get("pipeline"),
                "channel": item.get("channel"),
                "topic": item.get("topic"),
                "has_pts": "pts" in item,
                "has_highPts": "highPts" in item,
                "has_seq": "seq" in item,
                "has_timestamp": "timestamp" in item,
            }
        )
    return {"items": shapes}
