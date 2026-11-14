"""Stable connector contracts for platform adapters and business facts."""

from __future__ import annotations

from collections.abc import AsyncIterator, Sequence
from dataclasses import dataclass
from typing import Protocol

from cs_agent.schemas import PlatformEvent


@dataclass(frozen=True, slots=True)
class FactRequest:
    """Request for a set of external facts needed by one decision."""

    tenant_id: str
    shop_id: str
    conversation_id: str
    order_ids: tuple[str, ...]
    fact_types: tuple[str, ...]
    buyer_nicks: tuple[str, ...] = ()


@dataclass(frozen=True, slots=True)
class FactSnapshot:
    """Versioned facts returned by an external provider."""

    provider: str
    version: str
    fetched_at: str
    values: dict[str, object]
    stale: bool = False


class PlatformConnector(Protocol):
    """Adapter contract implemented by Qianniu, Pinduoduo, or replay sources."""

    platform: str

    async def events(self) -> AsyncIterator[PlatformEvent]:
        """Yield normalized events until the connector is stopped."""
        ...

    async def current_context(self, conversation_id: str) -> PlatformEvent | None:
        """Return the latest platform context for a conversation."""
        ...

    async def close(self) -> None:
        """Release browser, socket, or API resources."""
        ...


class FactProvider(Protocol):
    """Provider contract for logistics, cost, or other business facts."""

    name: str

    async def fetch(self, request: FactRequest) -> FactSnapshot:
        """Fetch a versioned fact snapshot for a decision."""
        ...


class ConnectorRegistry:
    """Registry that keeps platform and fact providers replaceable."""

    def __init__(self) -> None:
        self._platforms: dict[str, PlatformConnector] = {}
        self._platform_capabilities: set[str] = set()
        self._fact_providers: dict[str, FactProvider] = {}
        self._fact_provider_capabilities: set[str] = set()

    def register_platform(self, connector: PlatformConnector) -> None:
        """Register one platform connector by its stable platform name."""

        self._platforms[connector.platform] = connector
        self._platform_capabilities.add(connector.platform)

    def register_platform_name(self, platform: str) -> None:
        """Advertise an adapter capability before a browser session exists."""

        self._platform_capabilities.add(platform)

    def register_fact_provider(self, provider: FactProvider) -> None:
        """Register one external fact provider."""

        self._fact_providers[provider.name] = provider

    def register_fact_provider_name(self, name: str) -> None:
        """Advertise a fact-provider implementation before credentials exist."""

        self._fact_provider_capabilities.add(name)

    def platform_names(self) -> Sequence[str]:
        """Return registered platform names."""

        return tuple(sorted(self._platform_capabilities | set(self._platforms)))

    def fact_provider_names(self) -> Sequence[str]:
        """Return registered fact-provider names."""

        return tuple(sorted(self._fact_provider_capabilities | set(self._fact_providers)))
