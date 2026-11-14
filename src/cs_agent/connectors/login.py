"""Manual browser-login sessions for platform connector validation."""

from __future__ import annotations

import asyncio
import contextlib
import json
import logging
import os
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path
from typing import Any
from urllib.parse import urlencode, urlsplit
from uuid import uuid4

from cs_agent.connectors.protocols import FactRequest
from cs_agent.core.logging import log_event
from cs_agent.schemas import Attachment, DecisionRequest, PlatformEvent
from cs_agent.services.decision import DecisionService
from cs_agent.services.platform import PlatformEventService
from cs_agent.storage.sqlite import SQLiteStore

LOGGER = logging.getLogger(__name__)
PLATFORM_LOGIN_URLS = {
    "pdd": "https://mms.pinduoduo.com/",
    "qianniu": "https://myseller.taobao.com/",
}


@dataclass(slots=True)
class LoginSession:
    """Public state for one persistent browser profile."""

    login_id: str
    platform: str
    profile_directory: Path
    status: str = "starting"
    current_url: str = ""
    created_at: str = field(default_factory=lambda: datetime.now(UTC).isoformat())
    last_checked_at: str = ""
    error: str | None = None
    context: Any = None
    playwright: Any = None
    capture_status: str = "not_started"
    events_seen: int = 0
    last_event_at: str | None = None
    last_decision_status: str | None = None
    last_decision_preview: str | None = None
    capture_error: str | None = None
    capture_task: Any = None
    auto_connect_task: Any = None
    capture_stop: Any = None
    decision_tasks: set[Any] = field(default_factory=set)
    cookie_snapshot: dict[str, str] = field(default_factory=dict)
    connector: Any = None
    transport: str = "browser"
    connect_lock: Any = field(default_factory=asyncio.Lock)
    browser_ws_diagnostics: dict[str, Any] = field(
        default_factory=lambda: {
            "websockets_seen": 0,
            "frames_received": 0,
            "frames_sent": 0,
            "last_websocket_host": None,
            "last_frame_direction": None,
            "last_frame_at": None,
            "websocket_hosts": "",
        }
    )

    def public(self) -> dict[str, Any]:
        """Return status without cookies, storage state, or credentials."""

        diagnostics = getattr(self.connector, "diagnostics", None)
        return {
            "login_id": self.login_id,
            "platform": self.platform,
            "status": self.status,
            "current_url": self.current_url,
            "created_at": self.created_at,
            "last_checked_at": self.last_checked_at,
            "error": self.error,
            "capture_status": self.capture_status,
            "events_seen": self.events_seen,
            "last_event_at": self.last_event_at,
            "last_decision_status": self.last_decision_status,
            "last_decision_preview": self.last_decision_preview,
            "capture_error": self.capture_error,
            "transport": self.transport,
            "capture_diagnostics": diagnostics() if callable(diagnostics) else None,
            "browser_ws_diagnostics": dict(self.browser_ws_diagnostics),
        }


class BrowserLoginManager:
    """Open persistent browser profiles for manual platform login."""

    def __init__(self, profile_root: Path, store: SQLiteStore | None = None) -> None:
        self.profile_root = profile_root
        self.store = store
        self.sessions: dict[str, LoginSession] = {}

    async def start(self, platform: str, *, transport: str = "browser") -> LoginSession:
        """Open a visible browser and navigate to the platform login page."""

        normalized = platform.lower()
        if normalized not in PLATFORM_LOGIN_URLS:
            raise ValueError(f"Unsupported platform: {platform}")
        selected_transport = transport.lower()
        if selected_transport not in {"browser", "auto", "api", "direct_ws", "accs_ws"}:
            raise ValueError(f"Unsupported connector transport: {transport}")
        if normalized != "qianniu" and selected_transport != "browser":
            raise ValueError(f"Transport {selected_transport} is only supported by qianniu")
        try:
            from playwright.async_api import async_playwright
        except ImportError as exc:
            raise RuntimeError(
                "Playwright is not installed. Run: uv sync && uv run playwright install chromium"
            ) from exc

        # One browser profile per platform: retire older sessions first so a
        # new launch never fights a leftover Chromium for the profile lock.
        for old_id, old_session in list(self.sessions.items()):
            if old_session.platform == normalized and old_session.status not in {"closed", "not_found"}:
                with contextlib.suppress(Exception):
                    await self.close(old_id)

        login_id = f"login_{uuid4().hex[:16]}"
        profile_directory = self.profile_root / normalized
        profile_directory.mkdir(parents=True, exist_ok=True)
        session = LoginSession(
            login_id=login_id,
            platform=normalized,
            profile_directory=profile_directory,
            transport=selected_transport,
        )
        self.sessions[login_id] = session
        try:
            playwright = await async_playwright().start()
            context = await playwright.chromium.launch_persistent_context(
                user_data_dir=str(profile_directory),
                headless=False,
                viewport={"width": 1440, "height": 960},
            )
            self._install_browser_ws_probe(session, context)
            page = context.pages[0] if context.pages else await context.new_page()
            await page.goto(PLATFORM_LOGIN_URLS[normalized], wait_until="domcontentloaded")
            session.context = context
            session.playwright = playwright
            session.status = "browser_open"
            session.current_url = page.url
            session.last_checked_at = datetime.now(UTC).isoformat()
            if normalized == "qianniu":
                # Snapshot cookies immediately: the user may close the window
                # at any time, and reconnects must not depend on a live page.
                with contextlib.suppress(Exception):
                    session.cookie_snapshot = {
                        str(cookie.get("name")): str(cookie.get("value"))
                        for cookie in await context.cookies()
                        if str(cookie.get("domain", "")).endswith("taobao.com")
                    }
            if normalized == "qianniu" and selected_transport in {"browser", "auto", "direct_ws", "accs_ws"}:
                session.auto_connect_task = asyncio.create_task(self._auto_connect(login_id))
            log_event(
                LOGGER,
                logging.INFO,
                "platform.login.browser_open",
                platform=normalized,
                login_id=login_id,
                landing_url=page.url[:120],
            )
        except Exception as exc:
            session.status = "error"
            session.error = type(exc).__name__
            log_event(
                LOGGER,
                logging.ERROR,
                "platform.login.start_failed",
                platform=normalized,
                login_id=login_id,
                error_type=type(exc).__name__,
            )
        return session

    async def status(self, login_id: str) -> LoginSession:
        """Refresh and return one login session's browser status."""

        session = self.sessions.get(login_id)
        if session is None:
            raise KeyError(login_id)
        if session.context is not None:
            self._refresh_browser_state(session)
            session.last_checked_at = datetime.now(UTC).isoformat()
            if session.status == "browser_open" and self._looks_authenticated(session):
                session.status = "logged_in_candidate"
        return session

    async def close(self, login_id: str) -> None:
        """Close a browser context without deleting its persistent profile."""

        session = self.sessions.get(login_id)
        if session is None:
            raise KeyError(login_id)
        if session.capture_stop is not None:
            session.capture_stop.set()
        if session.auto_connect_task is not None and not session.auto_connect_task.done():
            session.auto_connect_task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await session.auto_connect_task
        if session.connector is not None:
            with contextlib.suppress(Exception, asyncio.TimeoutError, TimeoutError):
                await asyncio.wait_for(session.connector.close(), timeout=6)
        if session.auto_connect_task is not None and not session.auto_connect_task.done():
            session.auto_connect_task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await session.auto_connect_task
        if session.capture_task is not None and not session.capture_task.done():
            session.capture_task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await session.capture_task
        for task in list(session.decision_tasks):
            task.cancel()
        for task in list(session.decision_tasks):
            with contextlib.suppress(asyncio.CancelledError):
                await task
        if session.context is not None or session.playwright is not None:
            await self._teardown_browser(session)
        session.status = "closed"
        session.capture_status = "stopped"
        log_event(LOGGER, logging.INFO, "platform.login.closed", login_id=login_id, platform=session.platform)

    @staticmethod
    async def _teardown_browser(session: LoginSession, timeout: float = 8.0) -> None:
        """Close Playwright resources with a deadline.

        Chromium occasionally hangs on close while a page keeps a WebSocket
        open; the session must still be marked closed so the console does not
        wait on the API, and leftover processes are killed as a fallback.
        """

        async def _cleanup() -> None:
            if session.context is not None:
                with contextlib.suppress(Exception):
                    await session.context.close()
            if session.playwright is not None:
                with contextlib.suppress(Exception):
                    await session.playwright.stop()

        try:
            await asyncio.wait_for(_cleanup(), timeout=timeout)
        except TimeoutError:
            log_event(
                LOGGER,
                logging.WARNING,
                "platform.login.close_timeout",
                platform=session.platform,
                login_id=session.login_id,
            )
            BrowserLoginManager._kill_profile_processes(session.profile_directory)

    @staticmethod
    def _kill_profile_processes(profile_directory: Any) -> None:
        """Kill leftover Chromium processes still holding a browser profile."""

        target = str(profile_directory)
        proc_root = Path("/proc")
        try:
            candidates = sorted(proc_root.iterdir())
        except OSError:
            return
        for entry in candidates:
            if not entry.name.isdigit():
                continue
            try:
                cmdline = (entry / "cmdline").read_bytes().replace(b"\x00", b" ").decode("utf-8", errors="ignore")
            except OSError:
                continue
            if "chrome" in cmdline.lower() and target in cmdline:
                with contextlib.suppress(OSError, ProcessLookupError):
                    os.kill(int(entry.name), 9)

    @staticmethod
    def _looks_authenticated(session: LoginSession) -> bool:
        """Use a browser hint; the adapter still validates the real IM session."""

        url = session.current_url.lower()
        return "login" not in url and any(host in url for host in ("pinduoduo.com", "taobao.com"))

    @staticmethod
    def _install_browser_ws_probe(session: LoginSession, context: Any) -> None:
        """Count browser WebSocket frames without retaining payload contents."""

        diagnostics = session.browser_ws_diagnostics

        def attach_websocket(websocket: Any) -> None:
            try:
                host = urlsplit(str(websocket.url)).netloc or "unknown"
            except Exception:  # noqa: BLE001 - diagnostics must never break login
                host = "unknown"
            diagnostics["websockets_seen"] = int(diagnostics.get("websockets_seen", 0)) + 1
            hosts = {item for item in str(diagnostics.get("websocket_hosts", "")).split(",") if item}
            hosts.add(host)
            diagnostics["websocket_hosts"] = ",".join(sorted(hosts))
            diagnostics["last_websocket_host"] = host

            def record_frame(direction: str) -> None:
                key = f"frames_{direction}"
                diagnostics[key] = int(diagnostics.get(key, 0)) + 1
                diagnostics["last_frame_direction"] = direction
                diagnostics["last_frame_at"] = datetime.now(UTC).isoformat()

            websocket.on("framereceived", lambda _payload: record_frame("received"))
            websocket.on("framesent", lambda _payload: record_frame("sent"))

        for page in context.pages:
            page.on("websocket", attach_websocket)
        context.on("page", lambda page: page.on("websocket", attach_websocket))

    @staticmethod
    def _refresh_browser_state(session: LoginSession) -> None:
        pages = session.context.pages if session.context is not None else []
        if pages:
            session.current_url = pages[0].url

    async def connect(self, login_id: str) -> LoginSession:
        """Start a platform event listener after the browser session is authenticated."""

        session = self.sessions.get(login_id)
        if session is None:
            raise KeyError(login_id)
        async with session.connect_lock:
            if session.capture_task and not session.capture_task.done():
                return session
            if self.store is None:
                session.capture_status = "error"
                session.capture_error = "运行时存储未配置"
                return session
            session.capture_stop = asyncio.Event()
            session.capture_status = "connecting"
            session.capture_error = None
            if session.platform == "pdd":
                session.capture_task = asyncio.create_task(self._capture_pdd(session))
            elif session.platform == "qianniu":
                # A browser session is an explicit non-OAuth path. Only an
                # explicitly selected "auto" session may consult the process
                # default, so a user choice in the console is not overwritten.
                transport = session.transport
                if transport == "auto":
                    transport = os.getenv("CS_AGENT_QIANNIU_TRANSPORT", "auto").lower()
                credentials = None
                if transport in {"api", "auto"}:
                    from cs_agent.connectors.taobao_top import TaobaoTopCredentials

                    credentials = TaobaoTopCredentials.from_env(self.store)
                if transport == "api" and (credentials is None or not credentials.authorized):
                    session.capture_status = "error"
                    session.capture_error = "官方 API 模式需要 AppKey、AppSecret 和授权 session"
                    return session
                if transport == "direct_ws":
                    from cs_agent.connectors.qianniu_direct_ws import QianniuDirectWsConnector

                    session.connector = QianniuDirectWsConnector(
                        session.context,
                        shop_id=os.getenv("CS_AGENT_QIANNIU_SHOP_ID", "qianniu-direct-ws"),
                        tenant_id=os.getenv("CS_AGENT_TENANT_ID", "default"),
                        initial_cookies=session.cookie_snapshot or None,
                    )
                elif transport == "accs_ws":
                    from cs_agent.connectors.qianniu_accs_ws import QianniuAccsWsConnector

                    session.connector = QianniuAccsWsConnector(
                        session.context,
                        shop_id=os.getenv("CS_AGENT_QIANNIU_SHOP_ID", "qianniu-accs-ws"),
                        tenant_id=os.getenv("CS_AGENT_TENANT_ID", "default"),
                        initial_cookies=session.cookie_snapshot or None,
                    )
                elif credentials is not None and credentials.authorized and transport in {"api", "auto"}:
                    from cs_agent.connectors.qianniu_api import QianniuApiConnector, QianniuOpenApi
                    from cs_agent.connectors.taobao_top import TaobaoTopClient

                    try:
                        poll_interval = float(os.getenv("CS_AGENT_QIANNIU_POLL_INTERVAL", "5"))
                    except ValueError:
                        poll_interval = 5.0
                    session.connector = QianniuApiConnector(
                        QianniuOpenApi(TaobaoTopClient(credentials)),
                        topic=os.getenv("CS_AGENT_QIANNIU_TOPIC", "item"),
                        poll_interval=poll_interval,
                        store=self.store,
                        cursor_key=f"qianniu.api.cursor.{os.getenv('CS_AGENT_QIANNIU_SHOP_ID', 'qianniu-browser')}",
                    )
                else:
                    from cs_agent.connectors.qianniu import QianniuConnector

                    session.connector = QianniuConnector(
                        session.context,
                        self.store,
                        shop_id=os.getenv("CS_AGENT_QIANNIU_SHOP_ID", "qianniu-browser"),
                        tenant_id=os.getenv("CS_AGENT_TENANT_ID", "default"),
                    )
                session.capture_task = asyncio.create_task(self._capture_qianniu(session))
            else:
                session.capture_status = "unsupported"
                session.capture_error = "该平台的消息适配器尚未安装"
        return session

    async def _maybe_close_browser_after_login(self, session: LoginSession) -> None:
        """Retire the visible browser once a headless-capable channel is live.

        The direct/ACCS adapters only need the browser to harvest cookies at
        startup; the message pipeline then runs on its own socket. Closing the
        window keeps the desktop clean while the profile retains the login.
        """

        if session.transport not in {"direct_ws", "accs_ws"}:
            return
        if os.getenv("CS_AGENT_QIANNIU_CLOSE_BROWSER_AFTER_LOGIN", "0").lower() in {"0", "false", "no"}:
            return
        await self._teardown_browser(session)
        session.context = None
        session.playwright = None
        log_event(
            LOGGER,
            logging.INFO,
            "platform.login.browser_released",
            platform=session.platform,
            login_id=session.login_id,
        )

    async def _auto_connect(self, login_id: str) -> None:
        """Wait for browser authentication and keep retrying the adapter automatically."""

        backoff = 2.0
        while True:
            session = self.sessions.get(login_id)
            if session is None or session.status in {"closed", "error"}:
                return
            if session.capture_stop is not None and session.capture_stop.is_set():
                return
            if session.context is None:
                await asyncio.sleep(backoff)
                continue
            self._refresh_browser_state(session)
            if not self._looks_authenticated(session):
                session.status = "browser_open"
                await asyncio.sleep(backoff)
                continue
            session.status = "logged_in_candidate"
            try:
                await self.connect(login_id)
            except asyncio.CancelledError:
                raise
            except Exception as exc:  # noqa: BLE001 - status is surfaced in the login card
                session.capture_status = "waiting_for_login"
                session.capture_error = str(exc)
            task = session.capture_task
            if task is not None:
                # Never swallow CancelledError here: close() cancels this
                # task and must be able to stop waiting immediately.
                try:
                    await task
                except asyncio.CancelledError:
                    raise
                except Exception:  # noqa: BLE001 - capture failures are surfaced on the session
                    pass
            if session.status in {"closed", "error"}:
                return
            if session.capture_stop is not None and session.capture_stop.is_set():
                return
            if session.capture_status == "stopped":
                session.capture_status = "waiting_for_login"
            await asyncio.sleep(backoff)
            backoff = min(backoff * 2, 15.0)

    async def _capture_qianniu(self, session: LoginSession) -> None:
        """Consume Qianniu browser events and pass them through the core runtime."""

        connector = session.connector
        try:
            await connector.start()
            session.capture_status = "connected"
            session.capture_error = None
            log_event(LOGGER, logging.INFO, "platform.capture.connected", platform=session.platform)
            await self._maybe_close_browser_after_login(session)
            session.cookie_snapshot = dict(getattr(connector, "_cookies", {}) or {})
            async for event in connector.events():
                await self._handle_normalized_event(session, event)
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # noqa: BLE001 - connector reports safe state to the console
            retryable = bool(getattr(exc, "retryable", False))
            session.capture_status = "waiting_for_login" if retryable else "error"
            if exc.__class__.__name__ in {"QianniuDirectWsError", "QianniuAccsWsError"}:
                session.capture_error = str(exc)
            else:
                session.capture_error = type(exc).__name__
            import traceback as _tb

            with contextlib.suppress(Exception), open("/tmp/qn_capture_fail.log", "a", encoding="utf-8") as handle:
                handle.write(
                    datetime.now(UTC).isoformat()
                    + " "
                    + type(exc).__name__
                    + " snapshot_cookies="
                    + str(len(session.cookie_snapshot))
                    + "\n"
                    + _tb.format_exc()[-1200:]
                    + "\n"
                )
            log_event(
                LOGGER,
                logging.WARNING,
                "platform.capture.failed",
                platform=session.platform,
                error_type=type(exc).__name__,
            )
        finally:
            if session.capture_status != "stopped":
                session.capture_status = "stopped"

    async def _handle_normalized_event(self, session: LoginSession, event: PlatformEvent) -> None:
        """Persist one adapter event and schedule a decision for buyer messages."""

        if self.store is None:
            return
        if event.platform == "qianniu" and "tenant_id" not in event.payload:
            event = event.model_copy(
                update={"payload": {**event.payload, "tenant_id": os.getenv("CS_AGENT_TENANT_ID", "default")}}
            )
        result = PlatformEventService(self.store).ingest(event)
        if result.duplicate:
            return
        session.events_seen += 1
        session.last_event_at = event.occurred_at.isoformat()
        provider = getattr(session.connector, "order_facts", None)
        customer_profile = event.payload.get("customer_profile")
        buyer_nick = customer_profile.get("nickname") if isinstance(customer_profile, dict) else None
        if provider is not None and buyer_nick:
            try:
                snapshot = await asyncio.wait_for(
                    provider.fetch(
                        FactRequest(
                            tenant_id=str(event.payload.get("tenant_id", "default")),
                            shop_id=event.shop_id,
                            conversation_id=event.conversation_id,
                            order_ids=tuple(event.order_ids),
                            fact_types=("order",),
                            buyer_nicks=(str(buyer_nick),),
                        )
                    ),
                    timeout=5.0,
                )
                self.store.update_conversation_facts(
                    event.conversation_id,
                    {
                        "provider": snapshot.provider,
                        "version": snapshot.version,
                        "fetched_at": snapshot.fetched_at,
                        "values": snapshot.values,
                        "stale": snapshot.stale,
                    },
                )
            except Exception as exc:  # noqa: BLE001 - facts must not stop message ingestion
                log_event(
                    LOGGER,
                    logging.WARNING,
                    "platform.facts.fetch_failed",
                    platform=event.platform,
                    error_type=type(exc).__name__,
                )
        if not event.message_text:
            return
        task = asyncio.create_task(self._run_decision(session, event, event.message_text, event.attachments))
        session.decision_tasks.add(task)
        task.add_done_callback(session.decision_tasks.discard)

    async def _capture_pdd(self, session: LoginSession) -> None:
        """Bridge PDD's browser-authenticated WebSocket into normalized events."""

        try:
            import httpx
            from websockets.asyncio.client import connect as websocket_connect
        except ImportError:
            session.capture_status = "error"
            session.capture_error = "缺少平台监听依赖"
            return
        reconnects = 0
        while not session.capture_stop.is_set():
            try:
                cookies = await session.context.cookies() if session.context is not None else []
                cookie_header = "; ".join(f"{item['name']}={item['value']}" for item in cookies)
                async with httpx.AsyncClient(timeout=12.0, headers={"Cookie": cookie_header}) as client:
                    token_response = await client.post(
                        "https://mms.pinduoduo.com/chats/getToken", data={"version": "3"}
                    )
                    token_response.raise_for_status()
                    token = self._find_token(token_response.json())
                if not token:
                    raise RuntimeError("token_missing")
                query = urlencode(
                    {"access_token": token, "role": "mall_cs", "client": "web", "version": "202506091557"}
                )
                ws_url = f"wss://m-ws.pinduoduo.com/?{query}"
                async with websocket_connect(
                    ws_url,
                    ping_interval=60,
                    ping_timeout=30,
                    open_timeout=15,
                    max_size=10**7,
                    compression=None,
                ) as websocket:
                    session.capture_status = "connected"
                    session.capture_error = None
                    reconnects = 0
                    log_event(LOGGER, logging.INFO, "platform.capture.connected", platform=session.platform)
                    async for raw in websocket:
                        if session.capture_stop.is_set():
                            break
                        await self._handle_pdd_payload(session, raw)
            except asyncio.CancelledError:
                raise
            except Exception as exc:  # noqa: BLE001 - connector must stay alive and expose safe state
                reconnects += 1
                session.capture_status = "error"
                session.capture_error = type(exc).__name__
                log_event(
                    LOGGER,
                    logging.WARNING,
                    "platform.capture.failed",
                    platform=session.platform,
                    error_type=type(exc).__name__,
                    reconnect_attempt=reconnects,
                )
                if reconnects >= 3:
                    break
                with contextlib.suppress(TimeoutError):
                    await asyncio.wait_for(session.capture_stop.wait(), timeout=3.0)
        if session.capture_status != "stopped":
            session.capture_status = "stopped"

    async def _handle_pdd_payload(self, session: LoginSession, raw: Any) -> None:
        if isinstance(raw, bytes):
            raw = raw.decode("utf-8", errors="ignore")
        try:
            payload = json.loads(raw) if isinstance(raw, str) else raw
        except (TypeError, json.JSONDecodeError):
            return
        if not isinstance(payload, dict):
            return
        message = payload.get("message") if isinstance(payload.get("message"), dict) else payload
        sender = message.get("from") if isinstance(message.get("from"), dict) else {}
        sender_role = str(sender.get("role") or "").lower()
        if sender_role and sender_role not in {"user", "buyer", "customer"}:
            return
        content = message.get("content")
        info = message.get("info") if isinstance(message.get("info"), dict) else {}
        buyer_id = str(sender.get("uid") or "") or None
        conversation_id = str(message.get("conv_id") or message.get("conversation_id") or buyer_id or "unknown")
        order_id = info.get("orderSequenceNo") or info.get("order_sequence_no")
        goods_id = info.get("goodsID") or info.get("goods_id")
        if not isinstance(content, str) or not content.strip():
            if not order_id and not goods_id:
                return
            content = None
        event_id = str(message.get("msg_id") or message.get("message_id") or f"pdd_{session.events_seen + 1}")
        occurred_at = datetime.now(UTC)
        attachments: list[Attachment] = []
        if message.get("type") in {"image", "img"}:
            attachments.append(
                Attachment(
                    attachment_id=f"{event_id}_image",
                    content_type="image/*",
                    uri=str(content),
                )
            )
        event = PlatformEvent(
            event_id=event_id,
            platform="pdd",
            shop_id="pdd-browser",
            conversation_id=f"pdd:{conversation_id}",
            event_type="message" if content else "order_update",
            occurred_at=occurred_at,
            buyer_id=buyer_id,
            order_ids=[str(order_id)] if order_id else [],
            product_ids=[str(goods_id)] if goods_id else [],
            message_text=content.strip() if isinstance(content, str) else None,
            attachments=attachments,
            payload={
                "source": "pdd_websocket",
                "customer_profile": {"nickname": message.get("nickname")} if message.get("nickname") else {},
            },
        )
        if self.store is None:
            return
        await self._handle_normalized_event(session, event)

    async def _run_decision(
        self, session: LoginSession, event: PlatformEvent, content: str, attachments: list[Attachment]
    ) -> None:
        """Run decision generation independently so the socket keeps receiving events."""

        try:
            decision = await DecisionService(self.store).decide(
                DecisionRequest(
                    tenant_id=str(event.payload.get("tenant_id", "default")),
                    platform=event.platform,
                    shop_id=event.shop_id,
                    conversation_id=event.conversation_id,
                    message=content,
                    order_ids=event.order_ids,
                    product_ids=event.product_ids,
                    attachment_ids=[item.attachment_id for item in attachments],
                )
            )
            session.last_decision_status = decision.generation_status
            session.last_decision_preview = (decision.reply_draft or decision.recommended_action)[:180]
        except Exception as exc:  # noqa: BLE001 - event ingestion remains successful
            session.last_decision_status = "error"
            log_event(LOGGER, logging.WARNING, "platform.capture.decision_failed", error_type=type(exc).__name__)

    @staticmethod
    def _find_token(value: Any) -> str | None:
        if isinstance(value, dict):
            for key, item in value.items():
                if key in {"access_token", "accessToken", "token"} and isinstance(item, str) and item:
                    return item
                found = BrowserLoginManager._find_token(item)
                if found:
                    return found
        elif isinstance(value, list):
            for item in value:
                found = BrowserLoginManager._find_token(item)
                if found:
                    return found
        return None
