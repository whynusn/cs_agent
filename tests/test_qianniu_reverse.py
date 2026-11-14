"""Tests for the reverse-engineered Qianniu channels (direct IMPaaS + ACCS H5)."""

from __future__ import annotations

import asyncio
import base64
import gzip
import json

import msgpack
import pytest

from cs_agent.connectors.qianniu_accs_ws import (
    QianniuAccsWsConnector,
    decode_accs_data,
    decompress_accs_payload,
    extract_message_records,
    frame_shape,
)
from cs_agent.connectors.qianniu_direct_ws import (
    QianniuDirectWsConnector,
    QianniuDirectWsError,
    _base64_bytes,
    _decode_messagepack,
    _decode_messagepack_values,
    decode_sync_frames,
    normalize_history_body,
)


class FakeWebSocket:
    def __init__(self) -> None:
        self.sent: list[dict] = []

    async def send(self, payload) -> None:
        text = payload.decode("utf-8") if isinstance(payload, bytes) else payload
        self.sent.append(json.loads(text))


# ---------------------------------------------------------------------------
# MessagePack decoding (multi-object, base64url tolerant)
# ---------------------------------------------------------------------------


def test_decode_messagepack_reads_every_packed_object() -> None:
    blob = msgpack.packb({"a": 1}) + msgpack.packb({"b": [1, 2]}) + msgpack.packb("tail")
    values = _decode_messagepack_values(base64.b64encode(blob).decode())

    assert values == [{"a": 1}, {"b": [1, 2]}, "tail"]


def test_decode_messagepack_supports_base64url() -> None:
    raw = msgpack.packb({"1": {"2": "c"}})
    values = _decode_messagepack_values(base64.urlsafe_b64encode(raw).decode())

    assert values == [{"1": {"2": "c"}}]
    assert _decode_messagepack(base64.urlsafe_b64encode(raw).decode()) == {"1": {"2": "c"}}


def test_base64_bytes_rejects_garbage() -> None:
    # Length % 4 == 1 can never be valid base64, even after the upstream-style
    # alphabet cleanup.
    with pytest.raises(ValueError):
        _base64_bytes("abcde")


def test_decode_sync_frames_keeps_json_and_msgpack_items() -> None:
    blob = base64.b64encode(msgpack.packb({"1": {"2": "conversation-1"}})).decode()
    frame = {
        "body": {
            "syncPushPackage": {
                "data": [
                    {"data": json.dumps({"plain": True})},
                    {"data": blob},
                    {"data": "not base64 !!"},
                    {"data": 42},
                ]
            }
        }
    }

    payloads = decode_sync_frames(frame)

    assert payloads == [{"plain": True}, {"1": {"2": "conversation-1"}}]


# ---------------------------------------------------------------------------
# Sync handshake: getState -> ackDiff echo
# ---------------------------------------------------------------------------


async def _drive_handshake(connector: QianniuDirectWsConnector, respond) -> None:
    task = asyncio.create_task(connector._sync_handshake())
    await asyncio.sleep(0.01)
    sent = [frame for frame in connector._websocket.sent if frame.get("lwp") == "/r/SyncStatus/getState"]
    assert sent, "getState frame must be sent"
    respond(sent[-1])
    await asyncio.wait_for(task, timeout=1.0)


def test_sync_handshake_echoes_server_state() -> None:
    connector = QianniuDirectWsConnector(None)
    connector._websocket = FakeWebSocket()
    state = {
        "pipeline": "sync",
        "channel": "sync",
        "topic": "sync",
        "highPts": 1700000000000,
        "pts": 1700000000001,
        "seq": 5,
        "timestamp": 1700000000,
    }

    def respond(get_state_frame) -> None:
        connector._resolve_pending(
            {"headers": {"mid": get_state_frame["headers"]["mid"]}, "code": 200, "body": state}
        )

    asyncio.run(_drive_handshake(connector, respond))

    acks = [frame for frame in connector._websocket.sent if frame.get("lwp") == "/r/SyncStatus/ackDiff"]
    # The handshake echoes the server cursor exactly once (goofish-style flow).
    assert len(acks) == 1
    assert acks[0]["body"] == [{**state, "tooLong2Tag": "PNM,1"}]
    assert connector.last_sync_state_shape == {
        "items": [
            {
                "keys": sorted(state),
                "pipeline": "sync",
                "channel": "sync",
                "topic": "sync",
                "has_pts": True,
                "has_highPts": True,
                "has_seq": True,
                "has_timestamp": True,
            }
        ]
    }


def test_sync_handshake_falls_back_to_zero_ack() -> None:
    connector = QianniuDirectWsConnector(None)
    connector._websocket = FakeWebSocket()
    connector.http_timeout = 0.05

    def respond(_frame) -> None:
        # No response at all: the handshake must time out and fall back.
        return None

    asyncio.run(_drive_handshake(connector, respond))

    acks = [frame for frame in connector._websocket.sent if frame.get("lwp") == "/r/SyncStatus/ackDiff"]
    assert acks[-1]["body"][0]["highPts"] == 0
    assert acks[-1]["body"][0]["topic"] == "sync"


def test_wait_response_timeout_is_retryable() -> None:
    connector = QianniuDirectWsConnector(None)

    async def scenario() -> None:
        try:
            await connector._wait_response("missing", 0.05)
        except QianniuDirectWsError as exc:
            assert exc.retryable is True
        else:
            raise AssertionError("expected timeout")

    asyncio.run(scenario())


# ---------------------------------------------------------------------------
# History pull normalization
# ---------------------------------------------------------------------------


def test_normalize_history_body_text_and_image() -> None:
    image_data = base64.b64encode(
        json.dumps({"url": "https://img.example.test/damage.jpg", "suffix": "jpeg"}).encode()
    ).decode()
    body = {
        "userMessageModels": [
            {
                "message": {
                    "messageId": "hist-2",
                    "createAt": 1763030400000,
                    "sender": {"uid": "buyer-42@cntaobao"},
                    "extension": {"sender_nick": "cntaobao买家甲"},
                    "content": {"contentType": 101, "custom": {"type": 7, "data": image_data}},
                }
            },
            {
                "message": {
                    "messageId": "hist-1",
                    "createAt": 1763030399000,
                    "sender": {"uid": "seller-1@cntaobao"},
                    "extension": {"sender_nick": "cntaobao客服"},
                    "content": {"contentType": 1, "text": {"text": "您好"}},
                }
            },
        ]
    }

    records = normalize_history_body(body, "conversation-9")

    assert [record["messageId"] for record in records] == ["hist-1", "hist-2"]
    assert records[0]["content"] == "您好"
    assert records[1]["sender"]["uid"] == "buyer-42"
    assert records[1]["attachments"][0]["url"] == "https://img.example.test/damage.jpg"


def test_emit_history_queues_buyer_and_skips_seller() -> None:
    connector = QianniuDirectWsConnector(None)
    connector._own_id = "seller-1"
    body = {
        "userMessageModels": [
            {
                "message": {
                    "messageId": "hist-1",
                    "createAt": 1763030399000,
                    "sender": {"uid": "seller-1@cntaobao"},
                    "extension": {"sender_nick": "cntaobao客服"},
                    "content": {"contentType": 1, "text": {"text": "您好"}},
                }
            },
            {
                "message": {
                    "messageId": "hist-2",
                    "createAt": 1763030400000,
                    "sender": {"uid": "buyer-42@cntaobao"},
                    "extension": {"sender_nick": "cntaobao买家甲"},
                    "content": {"contentType": 1, "text": {"text": "什么时候发货"}},
                }
            },
        ]
    }

    async def scenario() -> None:
        await connector._emit_history("conversation-9", body)

    asyncio.run(scenario())

    assert connector.pull_events == 1
    event = connector._queue.get_nowait()
    assert event.buyer_id == "buyer-42"
    assert event.message_text == "什么时候发货"
    assert event.payload["source"] == "qianniu_direct_ws_history"
    assert connector._queue.empty()


# ---------------------------------------------------------------------------
# ACCS H5 channel
# ---------------------------------------------------------------------------


def test_decompress_accs_gzip_payload() -> None:
    raw = gzip.compress(b'{"k": "v"}')

    assert decompress_accs_payload(raw, "GZIP") == b'{"k": "v"}'
    assert decompress_accs_payload(b'{"k": "v"}', "COMMON") == b'{"k": "v"}'


def test_decode_accs_data_plain_and_gzip() -> None:
    plain = base64.b64encode(b'{"a": 1}').decode()
    value, _raw, error = decode_accs_data({"data": plain, "compressType": "COMMON"})
    assert error is None
    assert value == {"a": 1}

    compressed = base64.b64encode(gzip.compress(b'{"b": 2}')).decode()
    value, _raw, error = decode_accs_data({"data": compressed, "compressType": "GZIP"})
    assert error is None
    assert value == {"b": 2}

    value, _raw, error = decode_accs_data({"data": "!!!", "compressType": "COMMON"})
    assert value is None
    assert error and error.startswith("base64:")


def test_frame_shape_never_contains_payload() -> None:
    shape = frame_shape(
        {"type": "DATA", "protocol": "ACCS_H5", "serviceId": "alsc-applet-msgbox", "data": "QUJD", "extHeader": {"34": "e30="}},
        decoded={"message": "x"},
    )

    assert shape["data_length"] == 4
    assert shape["ext_header_keys"] == ["34"]
    assert shape["decoded_keys"] == ["message"]
    assert "QUJD" not in json.dumps(shape)


def test_extract_message_records_walks_nested_payload() -> None:
    decoded = {
        "messages": [
            {
                "messageId": "accs-1",
                "senderUid": "buyer-9@cntaobao",
                "text": {"text": "在吗"},
                "time": 1763030400000,
                "cid": "conversation-3",
            }
        ],
        "extra": {"notice": {"body": "system"}},
    }

    records = extract_message_records(decoded, service_id="alsc-applet-msgbox")

    assert len(records) == 1
    assert records[0]["sender"]["uid"] == "buyer-9"
    assert records[0]["content"] == "在吗"
    assert records[0]["conversationId"] == "conversation-3"


def test_accs_data_frame_is_acked_and_normalized() -> None:
    connector = QianniuAccsWsConnector(None)
    connector._websocket = FakeWebSocket()
    payload = json.dumps(
        {
            "messages": [
                {
                    "messageId": "accs-1",
                    "senderUid": "buyer-9",
                    "text": {"text": "在吗"},
                    "time": 1763030400000,
                    "cid": "conversation-3",
                }
            ]
        }
    ).encode()
    frame = {
        "type": "DATA",
        "protocol": "ACCS_H5",
        "serviceId": "alsc-applet-msgbox",
        "dataId": "data-1",
        "source": "accs-server",
        "compressType": "COMMON",
        "data": base64.b64encode(payload).decode(),
    }

    async def scenario() -> None:
        await connector._consume_frame(frame)

    asyncio.run(scenario())

    ack = connector._websocket.sent[0]
    assert ack == {
        "type": "ACK",
        "protocol": "ACCS_H5",
        "dataId": "data-1",
        "serviceId": "alsc-applet-msgbox",
        "target": "accs-server",
        "source": "alsc-applet-msgbox",
    }
    assert connector.msgbox_frames == 1
    assert connector.acks_sent == 1
    event = connector._queue.get_nowait()
    assert event.buyer_id == "buyer-9"
    assert event.message_text == "在吗"
    assert event.payload["source"] == "qianniu_accs_ws"
    assert event.payload["tenant_id"] == "default"


def test_accs_heartbeat_frame_gets_heartbeat_ack() -> None:
    connector = QianniuAccsWsConnector(None)
    connector._websocket = FakeWebSocket()

    async def scenario() -> None:
        await connector._consume_frame({"type": "HEARTBEAT", "protocol": "HEARTBEAT_ACCS_H5", "data": ""})

    asyncio.run(scenario())

    assert connector._websocket.sent == [{"type": "ACK", "protocol": "HEARTBEAT_ACCS_H5", "data": ""}]
    assert connector.heartbeat_acks == 1


def test_accs_diagnostics_are_payload_free() -> None:
    connector = QianniuAccsWsConnector(None)
    connector._websocket = FakeWebSocket()

    async def scenario() -> None:
        await connector._consume_frame(
            {
                "type": "DATA",
                "protocol": "ACCS_H5",
                "serviceId": "other-service",
                "dataId": "d2",
                "compressType": "COMMON",
                "data": base64.b64encode(b'{"unrelated": true}').decode(),
            }
        )

    asyncio.run(scenario())

    diagnostics = connector.diagnostics()
    rendered = json.dumps(diagnostics, ensure_ascii=False)
    # Response key names are allowed by the sanitization policy; payload
    # values and raw base64 blobs are not.
    raw_b64 = base64.b64encode(b'{"unrelated": true}').decode()
    assert raw_b64 not in rendered
    assert "true" not in rendered
    assert diagnostics["data_frames"] == 1
    assert diagnostics["decoded_payloads"] == 1
    assert diagnostics["service_counts"] == {"other-service": 1}
