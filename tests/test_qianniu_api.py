import asyncio
import hashlib
import hmac
import json
from urllib.parse import parse_qs

import httpx

from cs_agent.connectors.protocols import FactRequest
from cs_agent.connectors.qianniu_api import (
    QianniuMessageWindow,
    QianniuOpenApi,
    QianniuOrderFactProvider,
    QianniuSendUnavailable,
)
from cs_agent.connectors.taobao_top import (
    TaobaoTopClient,
    TaobaoTopCredentials,
    build_oauth_authorize_url,
    build_signed_params,
)


def test_build_signed_params_uses_all_sorted_parameters() -> None:
    credentials = TaobaoTopCredentials(app_key="app", app_secret="secret", session="session", sign_method="hmac")
    signed = build_signed_params(
        "taobao.test.echo", {"z": "last", "a": "first"}, credentials, timestamp="2026-11-13 12:00:00"
    )
    canonical = "".join(f"{key}{signed[key]}" for key in sorted(signed) if key != "sign")
    expected = hmac.new(b"secret", canonical.encode(), hashlib.md5).hexdigest().upper()
    assert signed["sign"] == expected
    assert signed["timestamp"] == "2026-11-13 12:00:00"


def test_build_oauth_authorize_url_contains_state_and_redirect() -> None:
    url = build_oauth_authorize_url("app", "http://127.0.0.1/callback", "state-1")
    assert "https://oauth.taobao.com/authorize?" in url
    assert "client_id=app" in url
    assert "redirect_uri=http%3A%2F%2F127.0.0.1%2Fcallback" in url
    assert "state=state-1" in url


def test_top_client_queries_official_order_shape() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        values = parse_qs(request.content.decode())
        assert values["method"] == ["taobao.qianniu.sellerorder.buyer.query"]
        assert values["buyer_nick_list"] == ["cntaobaoBuyer"]
        return httpx.Response(
            200,
            json={
                "qianniu_sellerorder_buyer_query_response": {
                    "trade_order_list": {"trade_order": [{"order_id": "order-1", "pay_status": 2}]}
                }
            },
        )

    async def scenario() -> list[dict[str, object]]:
        client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
        top = TaobaoTopClient(
            TaobaoTopCredentials(app_key="app", app_secret="secret", session="session"),
            http_client=client,
        )
        api = QianniuOpenApi(top)
        orders = await api.query_buyer_orders(
            ("cntaobaoBuyer",), start_time="2026-11-01 00:00:00", end_time="2026-11-13 00:00:00"
        )
        await client.aclose()
        return orders

    assert asyncio.run(scenario()) == [{"order_id": "order-1", "pay_status": 2}]


def test_order_fact_provider_filters_requested_order_ids() -> None:
    class FakeApi:
        async def query_buyer_orders(self, buyer_nicks: tuple[str, ...], *, start_time: str, end_time: str):
            assert buyer_nicks == ("buyer",)
            return [{"order_id": "keep"}, {"order_id": "drop"}]

    async def scenario():
        snapshot = await QianniuOrderFactProvider(FakeApi()).fetch(
            FactRequest(
                tenant_id="default",
                shop_id="shop",
                conversation_id="conversation",
                order_ids=("keep",),
                fact_types=("order",),
                buyer_nicks=("buyer",),
            )
        )
        return snapshot

    snapshot = asyncio.run(scenario())
    assert snapshot.values["orders"] == [{"order_id": "keep"}]
    assert snapshot.version


def test_message_window_normalization_and_send_guard() -> None:
    window = QianniuMessageWindow(
        messages=[json.dumps({"messageId": "m-1", "conversationId": "buyer-1", "content": "你好"})],
        start_modified="2026-11-13 12:00:00",
        end_modified="2026-11-13 12:01:00",
    )
    assert QianniuOpenApi.normalize_window(window)[0].event_id == "qianniu:m-1"

    async def scenario() -> None:
        api = QianniuOpenApi.__new__(QianniuOpenApi)
        try:
            await api.send_workbench_message([])
        except QianniuSendUnavailable:
            return
        raise AssertionError("send guard did not run")

    asyncio.run(scenario())
