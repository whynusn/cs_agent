from pathlib import Path

from cs_agent.connectors.login import BrowserLoginManager, LoginSession


def test_browser_ws_probe_counts_frames_without_urls_or_payloads() -> None:
    class FakeWebSocket:
        url = "wss://wss-cntaobao.dingtalk.com/?token=must-not-leak"

        def __init__(self) -> None:
            self.handlers: dict[str, object] = {}

        def on(self, name: str, handler: object) -> None:
            self.handlers[name] = handler

    class FakePage:
        def __init__(self) -> None:
            self.handlers: dict[str, object] = {}

        def on(self, name: str, handler: object) -> None:
            self.handlers[name] = handler

    class FakeContext:
        def __init__(self) -> None:
            self.pages = [FakePage()]
            self.handlers: dict[str, object] = {}

        def on(self, name: str, handler: object) -> None:
            self.handlers[name] = handler

    session = LoginSession(
        login_id="login_probe",
        platform="qianniu",
        profile_directory=Path("data/browser_profiles/qianniu"),
    )
    context = FakeContext()
    BrowserLoginManager._install_browser_ws_probe(session, context)

    websocket_handler = context.pages[0].handlers["websocket"]
    websocket = FakeWebSocket()
    assert callable(websocket_handler)
    websocket_handler(websocket)
    received = websocket.handlers["framereceived"]
    sent = websocket.handlers["framesent"]
    assert callable(received) and callable(sent)
    received("payload")
    sent(b"payload")

    diagnostics = session.browser_ws_diagnostics
    assert diagnostics["websockets_seen"] == 1
    assert diagnostics["frames_received"] == 1
    assert diagnostics["frames_sent"] == 1
    assert diagnostics["last_websocket_host"] == "wss-cntaobao.dingtalk.com"
    assert diagnostics["websocket_hosts"] == "wss-cntaobao.dingtalk.com"
    assert "must-not-leak" not in str(diagnostics)
