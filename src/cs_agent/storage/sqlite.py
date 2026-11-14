"""Small SQLite persistence layer for the first vertical slice."""

from __future__ import annotations

import hashlib
import json
import sqlite3
from datetime import UTC, datetime
from pathlib import Path
from threading import RLock
from typing import Any

from cs_agent.schemas import KnowledgeUnit, PlatformEvent


def _utc_now() -> datetime:
    return datetime.now(UTC)


class SQLiteStore:
    """Thread-safe SQLite store with JSON payloads and simple indexed fields."""

    def __init__(self, database_path: Path) -> None:
        self._lock = RLock()
        self._connection = sqlite3.connect(database_path, check_same_thread=False)
        self._connection.row_factory = sqlite3.Row
        self._connection.execute("PRAGMA journal_mode=WAL")
        self._create_schema()

    def _create_schema(self) -> None:
        with self._lock, self._connection:
            self._connection.executescript(
                """
                CREATE TABLE IF NOT EXISTS knowledge_units (
                    knowledge_id TEXT PRIMARY KEY,
                    tenant_id TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    title TEXT NOT NULL,
                    status TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    payload TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_knowledge_tenant_status
                    ON knowledge_units (tenant_id, status);

                CREATE TABLE IF NOT EXISTS runtime_settings (
                    setting_key TEXT PRIMARY KEY,
                    setting_value TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS platform_events (
                    event_id TEXT PRIMARY KEY,
                    platform TEXT NOT NULL,
                    shop_id TEXT NOT NULL,
                    conversation_id TEXT NOT NULL,
                    occurred_at TEXT NOT NULL,
                    payload TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_events_conversation
                    ON platform_events (conversation_id, occurred_at);

                CREATE TABLE IF NOT EXISTS conversations (
                    conversation_id TEXT PRIMARY KEY,
                    revision INTEGER NOT NULL,
                    payload TEXT NOT NULL
                );
                """
            )
            columns = {row[1] for row in self._connection.execute("PRAGMA table_info(knowledge_units)").fetchall()}
            if "source_key" not in columns:
                self._connection.execute("ALTER TABLE knowledge_units ADD COLUMN source_key TEXT")
            self._connection.execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS uq_knowledge_tenant_source "
                "ON knowledge_units (tenant_id, source_key) WHERE source_key IS NOT NULL"
            )
            self._backfill_knowledge_keys()

    def _backfill_knowledge_keys(self) -> None:
        """Assign deterministic keys to legacy imports and remove exact duplicates."""

        rows = self._connection.execute(
            "SELECT knowledge_id, tenant_id, payload, source_key FROM knowledge_units ORDER BY created_at, knowledge_id"
        ).fetchall()
        seen: set[tuple[str, str]] = set()
        for row in rows:
            try:
                payload = json.loads(row["payload"])
            except json.JSONDecodeError:
                continue
            source = payload.get("source") or {}
            source_key = row["source_key"] or payload.get("source_key")
            if not source_key and source:
                raw = "\n".join(str(source.get(field, "")) for field in ("file_name", "location", "source_text"))
                if raw.strip():
                    source_key = hashlib.sha256(raw.encode("utf-8")).hexdigest()
            if not source_key:
                raw = "\n".join(
                    str(payload.get(field, "")) for field in ("kind", "title", "trigger", "content", "notes")
                )
                if raw.strip():
                    source_key = self._semantic_key(str(row["tenant_id"]), raw)
            if source_key:
                payload["source_key"] = source_key
            identity = (str(row["tenant_id"]), str(source_key)) if source_key else None
            if identity and identity in seen:
                self._connection.execute("DELETE FROM knowledge_units WHERE knowledge_id = ?", (row["knowledge_id"],))
                continue
            if identity:
                seen.add(identity)
            if source_key and (row["source_key"] != source_key or payload.get("source_key") != source_key):
                self._connection.execute(
                    "UPDATE knowledge_units SET source_key = ?, payload = ? WHERE knowledge_id = ?",
                    (source_key, json.dumps(payload, ensure_ascii=False), row["knowledge_id"]),
                )

    @staticmethod
    def _semantic_key(tenant_id: str, raw: str) -> str:
        return hashlib.sha256(f"semantic\n{tenant_id}\n{raw}".encode()).hexdigest()

    def add_knowledge(self, unit: KnowledgeUnit) -> KnowledgeUnit:
        """Insert or replace one knowledge unit."""

        if not unit.source_key:
            raw = "\n".join((unit.kind, unit.title, unit.trigger, unit.content, unit.notes))
            unit = unit.model_copy(update={"source_key": self._semantic_key(unit.tenant_id, raw)})
        with self._lock, self._connection:
            existing_id = None
            if unit.source_key:
                row = self._connection.execute(
                    "SELECT knowledge_id, payload FROM knowledge_units WHERE tenant_id = ? AND source_key = ?",
                    (unit.tenant_id, unit.source_key),
                ).fetchone()
                if row:
                    existing_id = row["knowledge_id"]
                    try:
                        previous = KnowledgeUnit.model_validate_json(row["payload"])
                        unit = unit.model_copy(update={"knowledge_id": existing_id, "version": previous.version + 1})
                    except ValueError:
                        unit = unit.model_copy(update={"knowledge_id": existing_id})
            self._connection.execute(
                """
                INSERT OR REPLACE INTO knowledge_units
                    (knowledge_id, tenant_id, kind, title, status, created_at, source_key, payload)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    unit.knowledge_id,
                    unit.tenant_id,
                    unit.kind,
                    unit.title,
                    unit.status,
                    unit.created_at.isoformat(),
                    unit.source_key,
                    unit.model_dump_json(),
                ),
            )
        return unit

    def list_knowledge(self, tenant_id: str = "default", status: str | None = None) -> list[KnowledgeUnit]:
        """List knowledge units for a tenant."""

        query = "SELECT payload FROM knowledge_units WHERE tenant_id = ?"
        params: list[Any] = [tenant_id]
        if status:
            query += " AND status = ?"
            params.append(status)
        query += " ORDER BY created_at, knowledge_id"
        with self._lock:
            rows = self._connection.execute(query, params).fetchall()
        items: list[KnowledgeUnit] = []
        seen: set[str] = set()
        for row in rows:
            try:
                item = KnowledgeUnit.model_validate_json(row["payload"])
            except ValueError:
                continue
            identity = item.source_key or item.knowledge_id
            if identity in seen:
                continue
            seen.add(identity)
            items.append(item)
        return items

    def get_setting(self, key: str, default: str | None = None) -> str | None:
        """Read a persisted runtime setting."""

        with self._lock:
            row = self._connection.execute(
                "SELECT setting_value FROM runtime_settings WHERE setting_key = ?", (key,)
            ).fetchone()
        return str(row["setting_value"]) if row else default

    def set_setting(self, key: str, value: str) -> None:
        """Persist a runtime setting atomically."""

        with self._lock, self._connection:
            self._connection.execute(
                "INSERT OR REPLACE INTO runtime_settings (setting_key, setting_value) VALUES (?, ?)",
                (key, value),
            )

    def get_knowledge(self, knowledge_id: str) -> KnowledgeUnit | None:
        """Get a knowledge unit by stable ID."""

        with self._lock:
            row = self._connection.execute(
                "SELECT payload FROM knowledge_units WHERE knowledge_id = ?", (knowledge_id,)
            ).fetchone()
        return KnowledgeUnit.model_validate_json(row["payload"]) if row else None

    def save_event(self, event: PlatformEvent) -> bool:
        """Save an event and return whether it was newly inserted."""

        with self._lock, self._connection:
            cursor = self._connection.execute(
                """
                INSERT OR IGNORE INTO platform_events
                    (event_id, platform, shop_id, conversation_id, occurred_at, payload)
                VALUES (?, ?, ?, ?, ?, ?)
                """,
                (
                    event.event_id,
                    event.platform,
                    event.shop_id,
                    event.conversation_id,
                    event.occurred_at.isoformat(),
                    event.model_dump_json(),
                ),
            )
        return cursor.rowcount == 1

    def update_conversation(self, event: PlatformEvent) -> tuple[int, str]:
        """Update conversation state and return revision and association status."""

        with self._lock:
            row = self._connection.execute(
                "SELECT revision, payload FROM conversations WHERE conversation_id = ?",
                (event.conversation_id,),
            ).fetchone()
            previous = json.loads(row["payload"]) if row else {}
            revision = int(row["revision"]) + 1 if row else 1
            order_ids = event.order_ids or previous.get("order_ids", [])
            association_status = "confirmed" if len(order_ids) == 1 else "ambiguous" if order_ids else "missing"
            state = {
                **previous,
                "conversation_id": event.conversation_id,
                "platform": event.platform,
                "shop_id": event.shop_id,
                "buyer_id": event.buyer_id or previous.get("buyer_id"),
                "customer_profile": event.payload.get("customer_profile") or previous.get("customer_profile", {}),
                "order_ids": order_ids,
                "order_item_ids": event.order_item_ids or previous.get("order_item_ids", []),
                "product_ids": event.product_ids or previous.get("product_ids", []),
                "last_message": event.message_text or previous.get("last_message"),
                "attachments": [item.model_dump() for item in event.attachments] or previous.get("attachments", []),
                "association_status": association_status,
                "context_revision": revision,
                "updated_at": _utc_now().isoformat(),
            }
            with self._connection:
                self._connection.execute(
                    "INSERT OR REPLACE INTO conversations (conversation_id, revision, payload) VALUES (?, ?, ?)",
                    (event.conversation_id, revision, json.dumps(state, ensure_ascii=False)),
                )
        return revision, association_status

    def get_conversation(self, conversation_id: str) -> dict[str, Any] | None:
        """Return the latest normalized conversation state."""

        with self._lock:
            row = self._connection.execute(
                "SELECT payload FROM conversations WHERE conversation_id = ?", (conversation_id,)
            ).fetchone()
        return json.loads(row["payload"]) if row else None

    def update_conversation_facts(self, conversation_id: str, snapshot: dict[str, Any]) -> None:
        """Attach the latest external fact snapshot without changing event revision."""

        with self._lock:
            row = self._connection.execute(
                "SELECT revision, payload FROM conversations WHERE conversation_id = ?",
                (conversation_id,),
            ).fetchone()
            if row is None:
                return
            state = json.loads(row["payload"])
            facts = state.get("fact_snapshots", {})
            facts[str(snapshot.get("provider", "unknown"))] = snapshot
            state["fact_snapshots"] = facts
            state["facts_updated_at"] = _utc_now().isoformat()
            with self._connection:
                self._connection.execute(
                    "UPDATE conversations SET payload = ? WHERE conversation_id = ?",
                    (json.dumps(state, ensure_ascii=False), conversation_id),
                )
