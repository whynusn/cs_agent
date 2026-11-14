"""Small async client for Taobao Open Platform signed requests."""

from __future__ import annotations

import hashlib
import hmac
import json
import os
from dataclasses import dataclass
from datetime import datetime
from typing import Any, Literal
from urllib.parse import urlencode
from zoneinfo import ZoneInfo

import httpx

TOP_ENDPOINT = "https://eco.taobao.com/router/rest"
TAOBAO_OAUTH_AUTHORIZE = "https://oauth.taobao.com/authorize"
TAOBAO_OAUTH_TOKEN = "https://oauth.taobao.com/token"
SignMethod = Literal["md5", "hmac", "hmac-sha256"]


class TopApiError(RuntimeError):
    """A transport or structured error returned by the TOP gateway."""

    def __init__(self, message: str, *, method: str = "", response: dict[str, Any] | None = None) -> None:
        super().__init__(message)
        self.method = method
        self.response = response or {}


@dataclass(frozen=True, slots=True)
class TaobaoTopCredentials:
    """Credentials required for a signed, authorized TOP request."""

    app_key: str
    app_secret: str
    session: str = ""
    endpoint: str = TOP_ENDPOINT
    sign_method: SignMethod = "hmac"
    partner_id: str = ""

    @property
    def configured(self) -> bool:
        return bool(self.app_key and self.app_secret)

    @property
    def authorized(self) -> bool:
        return self.configured and bool(self.session)

    @classmethod
    def from_env(cls, store: Any = None) -> TaobaoTopCredentials | None:
        """Read credentials without logging or exposing secret values."""

        app_key = os.getenv("CS_AGENT_QIANNIU_APP_KEY") or os.getenv("CS_AGENT_TAOBAO_APP_KEY")
        app_secret = os.getenv("CS_AGENT_QIANNIU_APP_SECRET") or os.getenv("CS_AGENT_TAOBAO_APP_SECRET")
        session = os.getenv("CS_AGENT_QIANNIU_SESSION") or os.getenv("CS_AGENT_TAOBAO_SESSION", "")
        if not session and store is not None:
            session = store.get_setting("qianniu.oauth.session", "") or ""
        if not app_key or not app_secret:
            return None
        sign_method = os.getenv("CS_AGENT_TAOBAO_SIGN_METHOD", "hmac").lower()
        if sign_method not in {"md5", "hmac", "hmac-sha256"}:
            raise ValueError("CS_AGENT_TAOBAO_SIGN_METHOD must be md5, hmac, or hmac-sha256")
        return cls(
            app_key=app_key,
            app_secret=app_secret,
            session=session,
            endpoint=os.getenv("CS_AGENT_TAOBAO_ENDPOINT", TOP_ENDPOINT),
            sign_method=sign_method,  # type: ignore[arg-type]
            partner_id=os.getenv("CS_AGENT_TAOBAO_PARTNER_ID", ""),
        )


@dataclass(frozen=True, slots=True)
class TaobaoOAuthToken:
    """Token response returned by the Taobao OAuth server."""

    access_token: str
    refresh_token: str = ""
    expires_in: int = 0
    re_expires_in: int = 0
    taobao_user_id: str = ""
    taobao_user_nick: str = ""


def build_oauth_authorize_url(client_id: str, redirect_uri: str, state: str, *, view: str = "web") -> str:
    """Build the official server-side OAuth authorization URL."""

    return f"{TAOBAO_OAUTH_AUTHORIZE}?{urlencode({'response_type': 'code', 'client_id': client_id, 'redirect_uri': redirect_uri, 'state': state, 'view': view})}"


class TaobaoOAuthClient:
    """Exchange an authorization code for the TOP session used by API calls."""

    def __init__(self, *, timeout: float = 12.0, http_client: httpx.AsyncClient | None = None) -> None:
        self._client = http_client or httpx.AsyncClient(timeout=timeout)
        self._owns_client = http_client is None

    async def exchange_code(
        self,
        *,
        code: str,
        client_id: str,
        client_secret: str,
        redirect_uri: str,
    ) -> TaobaoOAuthToken:
        try:
            response = await self._client.post(
                TAOBAO_OAUTH_TOKEN,
                data={
                    "code": code,
                    "grant_type": "authorization_code",
                    "client_id": client_id,
                    "client_secret": client_secret,
                    "redirect_uri": redirect_uri,
                },
            )
            response.raise_for_status()
            payload = response.json()
        except (httpx.HTTPError, ValueError) as exc:
            raise TopApiError(f"OAuth token exchange failed: {type(exc).__name__}") from exc
        if not isinstance(payload, dict) or not payload.get("access_token"):
            raise TopApiError("OAuth token response did not contain access_token")
        return TaobaoOAuthToken(
            access_token=str(payload["access_token"]),
            refresh_token=str(payload.get("refresh_token") or ""),
            expires_in=int(payload.get("expires_in") or 0),
            re_expires_in=int(payload.get("re_expires_in") or 0),
            taobao_user_id=str(payload.get("taobao_user_id") or ""),
            taobao_user_nick=str(payload.get("taobao_user_nick") or ""),
        )

    async def close(self) -> None:
        if self._owns_client:
            await self._client.aclose()


def _stringify(value: Any) -> str:
    if isinstance(value, (dict, list)):
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    if isinstance(value, bool):
        return "true" if value else "false"
    return str(value)


def build_signed_params(
    method: str,
    params: dict[str, Any],
    credentials: TaobaoTopCredentials,
    *,
    timestamp: str | None = None,
) -> dict[str, str]:
    """Build public parameters and the TOP signature without performing I/O."""

    request: dict[str, str] = {
        "app_key": credentials.app_key,
        "format": "json",
        "method": method,
        "sign_method": credentials.sign_method,
        "timestamp": timestamp or datetime.now(ZoneInfo("Asia/Shanghai")).strftime("%Y-%m-%d %H:%M:%S"),
        "v": "2.0",
    }
    if credentials.session:
        request["session"] = credentials.session
    if credentials.partner_id:
        request["partner_id"] = credentials.partner_id
    for key, value in params.items():
        if value is not None:
            request[key] = _stringify(value)

    canonical = "".join(f"{key}{request[key]}" for key in sorted(request))
    if credentials.sign_method == "md5":
        digest = hashlib.md5(f"{credentials.app_secret}{canonical}{credentials.app_secret}".encode()).hexdigest()
    elif credentials.sign_method == "hmac-sha256":
        digest = hmac.new(credentials.app_secret.encode(), canonical.encode(), hashlib.sha256).hexdigest()
    else:
        digest = hmac.new(credentials.app_secret.encode(), canonical.encode(), hashlib.md5).hexdigest()
    request["sign"] = digest.upper()
    return request


class TaobaoTopClient:
    """Async TOP gateway client with injectable HTTP transport for tests."""

    def __init__(
        self,
        credentials: TaobaoTopCredentials,
        *,
        timeout: float = 12.0,
        http_client: httpx.AsyncClient | None = None,
    ) -> None:
        if not credentials.configured:
            raise ValueError("Taobao TOP credentials are not configured")
        self.credentials = credentials
        self._client = http_client or httpx.AsyncClient(timeout=timeout)
        self._owns_client = http_client is None

    async def call(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        require_session: bool = True,
    ) -> dict[str, Any]:
        if require_session and not self.credentials.authorized:
            raise TopApiError("TOP session is not configured", method=method)
        request = build_signed_params(method, params or {}, self.credentials)
        try:
            response = await self._client.post(self.credentials.endpoint, data=request)
            response.raise_for_status()
            payload = response.json()
        except (httpx.HTTPError, ValueError) as exc:
            raise TopApiError(f"TOP request failed: {type(exc).__name__}", method=method) from exc
        if not isinstance(payload, dict):
            raise TopApiError("TOP response is not a JSON object", method=method)
        error = payload.get("error_response")
        if isinstance(error, dict):
            code = error.get("sub_code") or error.get("code") or "unknown"
            message = error.get("sub_msg") or error.get("msg") or "TOP API error"
            raise TopApiError(f"{code}: {message}", method=method, response=payload)
        return payload

    async def close(self) -> None:
        if self._owns_client:
            await self._client.aclose()
