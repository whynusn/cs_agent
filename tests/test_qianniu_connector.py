import asyncio
import base64
import json
from datetime import UTC

import httpx

from cs_agent.connectors.qianniu import QianniuConnector
from cs_agent.connectors.qianniu_direct_ws import (
    QianniuDirectWsConnector,
    QianniuDirectWsError,
    _cookie_value_for_host,
    _decode_messagepack,
    _extract_access_token,
    _mid,
    decode_sync_frame,
    decode_sync_frames,
    normalize_direct_payload,
)


def test_direct_ws_protocol_helpers_match_upstream_shapes() -> None:
    assert _mid().endswith(" 0")
    assert _mid()[:-2].isdigit()

    client = httpx.AsyncClient(trust_env=False)
    client.cookies.set("_m_h5_tk", "broad_1", domain=".taobao.com", path="/")
    client.cookies.set("_m_h5_tk", "specific_2", domain="h5api.m.taobao.com", path="/")
    assert _cookie_value_for_host(client, "_m_h5_tk", "h5api.m.taobao.com") == "specific_2"
    asyncio.run(client.aclose())


def test_direct_ws_marks_session_expired_as_retryable() -> None:
    try:
        _extract_access_token({"ret": ["FAIL_SYS_SESSION_EXPIRED::Session过期"]})
    except QianniuDirectWsError as exc:
        assert exc.retryable is True
    else:
        raise AssertionError("expected session expiry")


def test_direct_ws_only_uses_registration_response_for_ready_state() -> None:
    connector = QianniuDirectWsConnector(None)
    connector._register_mid = "register-mid"

    connector._mark_ready({"headers": {"mid": "sync-mid"}, "code": 400})
    assert not connector._ready_event.is_set()

    connector._mark_ready({"headers": {"mid": "register-mid"}, "code": 200})
    assert connector._ready_event.is_set()


def test_normalize_qianniu_buyer_message() -> None:
    events = QianniuConnector.normalize_payload(
        {
            "data": {
                "messages": [
                    {
                        "messageId": "ww-msg-1",
                        "conversationId": "buyer-42",
                        "sender": {"uid": "buyer-42", "role": "buyer"},
                        "content": "床有小划痕，怎么处理？",
                        "createTime": 1763030400000,
                        "orderId": "order-7",
                        "productId": "sku-9",
                        "nickname": "买家甲",
                    }
                ]
            }
        },
        source_url="https://work.taobao.com/api/message/list?access_token=secret#message",
        shop_id="shop-1",
    )

    assert len(events) == 1
    event = events[0]
    assert event.event_id == "qianniu:ww-msg-1"
    assert event.conversation_id == "qianniu:buyer-42"
    assert event.shop_id == "shop-1"
    assert event.buyer_id == "buyer-42"
    assert event.order_ids == ["order-7"]
    assert event.product_ids == ["sku-9"]
    assert event.message_text == "床有小划痕，怎么处理？"
    assert event.occurred_at.tzinfo == UTC
    assert event.payload["source_url"] == "https://work.taobao.com/api/message/list"


def test_normalize_skips_seller_and_keeps_attachment() -> None:
    events = QianniuConnector.normalize_payload(
        {
            "items": [
                {
                    "id": "seller-msg",
                    "conversationId": "buyer-42",
                    "from": {"role": "seller", "uid": "seller-1"},
                    "content": "客服回复",
                },
                {
                    "id": "buyer-msg",
                    "conversationId": "buyer-42",
                    "from": {"role": "buyer", "uid": "buyer-42"},
                    "content": "图片看不清",
                    "attachments": [{"url": "https://img.example.test/damage.jpg", "contentType": "image/jpeg"}],
                },
            ]
        }
    )

    assert [event.event_id for event in events] == ["qianniu:buyer-msg"]
    assert events[0].attachments[0].content_type == "image/jpeg"
    assert events[0].attachments[0].uri.endswith("damage.jpg")


def test_normalize_does_not_emit_unrelated_json() -> None:
    assert QianniuConnector.normalize_payload({"data": {"count": 3}, "status": "ok"}) == []


def test_connector_attaches_to_existing_and_new_pages() -> None:
    class FakePage:
        def __init__(self) -> None:
            self.handlers: dict[str, object] = {}

        def on(self, name: str, handler: object) -> None:
            self.handlers[name] = handler

        def off(self, name: str, handler: object) -> None:
            assert self.handlers.get(name) is handler
            self.handlers.pop(name, None)

    class FakeContext:
        def __init__(self) -> None:
            self.pages = [FakePage()]
            self.handlers: dict[str, object] = {}

        def on(self, name: str, handler: object) -> None:
            self.handlers[name] = handler

        def off(self, name: str, handler: object) -> None:
            assert self.handlers.get(name) is handler
            self.handlers.pop(name, None)

    async def scenario() -> None:
        context = FakeContext()
        connector = QianniuConnector(context)
        await connector.start()
        assert set(context.handlers) == {"response", "page"}
        assert "websocket" in context.pages[0].handlers
        await connector.close()
        assert not context.handlers
        assert not context.pages[0].handlers

    asyncio.run(scenario())


def test_normalize_direct_ws_nested_message() -> None:
    events = normalize_direct_payload(
        {
            "1": {
                "1": {"1": "buyer-42@cntaobao"},
                "2": "conversation-9",
                "6": {"2": {"1": "请问什么时候发货？"}},
                "10": {"sender_nick": "cntaobaoBuyer"},
            }
        },
        own_nick="seller",
    )

    assert len(events) == 1
    assert events[0].buyer_id == "buyer-42"
    assert events[0].conversation_id == "qianniu:conversation-9"
    assert events[0].message_text == "请问什么时候发货？"
    assert events[0].payload["source"] == "qianniu_direct_ws"


def test_normalize_direct_ws_image_message() -> None:
    image_data = base64.b64encode(
        json.dumps(
            {
                "fileId": "file-1",
                "url": "https://img.example.test/damage.jpg",
                "width": 800,
                "height": 600,
                "suffix": "jpeg",
            }
        ).encode()
    ).decode()
    events = normalize_direct_payload(
        {
            "1": {
                "1": {"1": "buyer-42@cntaobao"},
                "2": "conversation-9",
                "3": "message-9",
                "5": 1763030400000,
                "6": {"1": 101, "3": {"4": 7, "5": image_data}},
                "10": {"sender_nick": "cntaobao买家甲"},
            }
        },
        own_nick="seller",
        own_id="seller-1",
    )

    assert len(events) == 1
    assert events[0].event_id == "qianniu:message-9"
    assert events[0].event_type == "attachment"
    assert events[0].message_text is None
    assert events[0].attachments[0].uri == "https://img.example.test/damage.jpg"
    assert events[0].attachments[0].content_type == "image/jpeg"
    assert events[0].occurred_at.year == 2025


def test_normalize_direct_ws_filters_own_user_id() -> None:
    events = normalize_direct_payload(
        {
            "1": {
                "1": {"1": "seller-1@cntaobao"},
                "2": "conversation-9",
                "6": {"1": 1, "2": {"1": "客服回复"}},
            }
        },
        own_id="seller-1",
    )

    assert events == []


def test_decode_sync_frame_accepts_plain_json_payload() -> None:
    frame = {"body": {"syncPushPackage": {"data": [{"data": '{"message":"hi"}'}]}}}

    assert decode_sync_frame(frame) == {"message": "hi"}


def test_decode_sync_frame_accepts_base64_messagepack_payload() -> None:
    encoded = "gQGEAYEBrmJ1eWVyQGNudGFvYmFvAqNjaWQGgQKBAaVoZWxsbwqBq3NlbmRlcl9uaWNrq3NlbmRlcl9uaWNr"
    frame = {"body": {"syncPushPackage": {"data": [{"data": encoded}]}}}

    assert decode_sync_frame(frame) == {
        "1": {
            "1": {"1": "buyer@cntaobao"},
            "2": "cid",
            "6": {"2": {"1": "hello"}},
            "10": {"sender_nick": "sender_nick"},
        }
    }


def test_decode_sync_frames_keeps_later_messages_after_state_payload() -> None:
    encoded = "gQGEAYEBrmJ1eWVyQGNudGFvYmFvAqNjaWQGgQKBAaVoZWxsbwqBq3NlbmRlcl9uaWNrq3NlbmRlcl9uaWNr"
    frame = {
        "body": {
            "syncPushPackage": {
                "data": [{"data": '{"state":"conversation-opened"}'}, {"data": encoded}]
            }
        }
    }

    payloads = decode_sync_frames(frame)

    assert len(payloads) == 2
    assert payloads[0] == {"state": "conversation-opened"}
    assert payloads[1]["1"]["2"] == "cid"


def test_messagepack_decoder_matches_upstream_tolerant_tail_behavior() -> None:
    encoded = "gQGEAYEBrmJ1eWVyQGNudGFvYmFvAqNjaWQGgQKBAaVoZWxsbwqBq3NlbmRlcl9uaWNrq3NlbmRlcl9uaWNr"

    assert _decode_messagepack(encoded + "AAAA") == {
        "1": {
            "1": {"1": "buyer@cntaobao"},
            "2": "cid",
            "6": {"2": {"1": "hello"}},
            "10": {"sender_nick": "sender_nick"},
        }
    }


def test_direct_ws_consumes_message_after_state_payload() -> None:
    encoded = "gQGEAYEBrmJ1eWVyQGNudGFvYmFvAqNjaWQGgQKBAaVoZWxsbwqBq3NlbmRlcl9uaWNrq3NlbmRlcl9uaWNr"

    async def scenario() -> None:
        connector = QianniuDirectWsConnector(None)
        await connector._consume_frame(
            {
                "body": {
                    "syncPushPackage": {
                        "data": [{"data": '{"state":"conversation-opened"}'}, {"data": encoded}]
                    }
                }
            }
        )
        event = await connector._queue.get()
        assert event is not None
        assert event.message_text == "hello"
        assert event.conversation_id == "qianniu:cid"

    asyncio.run(scenario())
