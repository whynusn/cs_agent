"""Small SQLite persistence layer for the first vertical slice."""

from __future__ import annotations

import hashlib
import json
import sqlite3
from contextlib import contextmanager
from datetime import UTC, datetime
from pathlib import Path
from threading import RLock
from typing import Any

from cs_agent.schemas import KnowledgeUnit, PlatformEvent


def _utc_now() -> datetime:
    return datetime.now(UTC)


def _row_dict(row: sqlite3.Row | None) -> dict[str, Any] | None:
    return dict(row) if row is not None else None


def _merge_ids(previous: Any, current: Any) -> list[str]:
    """Merge conversation IDs in first-seen order without coercing malformed values."""

    merged: list[str] = []
    seen: set[str] = set()
    for values in (previous, current):
        if not isinstance(values, (list, tuple)):
            continue
        for value in values:
            if not isinstance(value, str):
                continue
            normalized = value.strip()
            if normalized and normalized not in seen:
                seen.add(normalized)
                merged.append(normalized)
    return merged


class SQLiteStore:
    """Thread-safe SQLite store with JSON payloads and simple indexed fields."""

    def __init__(self, database_path: Path) -> None:
        self._lock = RLock()
        self._tx_depth = 0
        self._connection = sqlite3.connect(database_path, check_same_thread=False, timeout=5)
        self._connection.row_factory = sqlite3.Row
        self._connection.execute("PRAGMA journal_mode=WAL")
        self._connection.execute("PRAGMA busy_timeout=5000")
        self._connection.execute("PRAGMA foreign_keys=ON")
        self._connection.execute("PRAGMA synchronous=NORMAL")
        self._create_schema()

    @contextmanager
    def _write(self):
        """Run one write context, committing only at the outermost boundary."""

        with self._lock:
            outer = self._tx_depth == 0
            self._tx_depth += 1
            try:
                yield
            except BaseException:
                self._tx_depth -= 1
                if outer:
                    self._connection.rollback()
                raise
            else:
                self._tx_depth -= 1
                if outer:
                    self._connection.commit()

    @contextmanager
    def transaction(self):
        """Group multiple store writes into one atomic savepoint-backed transaction."""

        with self._lock:
            self._tx_depth += 1
            name = f"cs_agent_tx_{self._tx_depth}"
            self._connection.execute(f"SAVEPOINT {name}")
            try:
                yield
            except BaseException:
                self._connection.execute(f"ROLLBACK TO {name}")
                self._connection.execute(f"RELEASE {name}")
                self._tx_depth -= 1
                raise
            else:
                self._connection.execute(f"RELEASE {name}")
                self._tx_depth -= 1

    @property
    def connection(self) -> sqlite3.Connection:
        """Expose the connection for integration tests and maintenance scripts."""

        return self._connection

    @property
    def ingestion(self):
        """Lazy standard-protocol ingestion facade bound to this store."""

        from cs_agent.ingestion.service import IngestionService

        return IngestionService(self)

    @property
    def session_service(self):
        """Lazy canonical session facade bound to this store."""

        from cs_agent.ingestion.sessions import SessionService

        return SessionService(self)

    def _create_schema(self) -> None:
        with self._write():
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

                CREATE TABLE IF NOT EXISTS knowledge_history (
                    knowledge_id TEXT NOT NULL,
                    version INTEGER NOT NULL,
                    tenant_id TEXT NOT NULL,
                    status TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    recorded_at TEXT NOT NULL,
                    PRIMARY KEY (knowledge_id, version)
                );
                CREATE INDEX IF NOT EXISTS idx_knowledge_history_tenant
                    ON knowledge_history (tenant_id, knowledge_id);

                CREATE TABLE IF NOT EXISTS knowledge_snapshots (
                    snapshot_id TEXT PRIMARY KEY,
                    tenant_id TEXT NOT NULL,
                    unit_count INTEGER NOT NULL,
                    payload TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS runtime_settings (
                    setting_key TEXT PRIMARY KEY,
                    setting_value TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS llm_endpoints (
                    endpoint_id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    base_url TEXT NOT NULL,
                    model TEXT NOT NULL,
                    capabilities_json TEXT NOT NULL DEFAULT '[]',
                    priority INTEGER NOT NULL DEFAULT 100,
                    max_concurrency INTEGER NOT NULL DEFAULT 1,
                    timeout_ms INTEGER NOT NULL DEFAULT 8000,
                    privacy_class TEXT NOT NULL DEFAULT 'local',
                    enabled INTEGER NOT NULL DEFAULT 1,
                    api_key_env TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_llm_endpoints_enabled_priority
                    ON llm_endpoints (enabled, priority);

                CREATE TABLE IF NOT EXISTS llm_calls (
                    call_id TEXT PRIMARY KEY,
                    endpoint_id TEXT,
                    purpose TEXT NOT NULL,
                    status TEXT NOT NULL,
                    latency_ms REAL NOT NULL DEFAULT 0,
                    response_chars INTEGER NOT NULL DEFAULT 0,
                    error_code TEXT,
                    created_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS platform_events (
                    event_id TEXT PRIMARY KEY,
                    platform TEXT NOT NULL,
                    shop_id TEXT NOT NULL,
                    conversation_id TEXT NOT NULL,
                    occurred_at TEXT NOT NULL,
                    payload TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS conversations (
                    platform TEXT NOT NULL DEFAULT '',
                    shop_id TEXT NOT NULL DEFAULT '',
                    account_id TEXT NOT NULL DEFAULT '',
                    conversation_id TEXT NOT NULL,
                    revision INTEGER NOT NULL,
                    payload TEXT NOT NULL,
                    PRIMARY KEY (platform, shop_id, account_id, conversation_id)
                );

                CREATE TABLE IF NOT EXISTS collectors (
                    collector_id TEXT PRIMARY KEY,
                    shop_id TEXT,
                    last_seen_at TEXT,
                    payload TEXT NOT NULL DEFAULT '{}'
                );

                CREATE TABLE IF NOT EXISTS knowledge_proposals (
                    proposal_id TEXT PRIMARY KEY,
                    tenant_id TEXT NOT NULL,
                    operation TEXT NOT NULL,
                    status TEXT NOT NULL,
                    base_knowledge_id TEXT,
                    proposed_payload TEXT NOT NULL,
                    reason TEXT,
                    evidence_event_ids TEXT NOT NULL DEFAULT '[]',
                    expected_version INTEGER,
                    created_at TEXT NOT NULL,
                    decided_at TEXT,
                    decided_by TEXT
                );
                CREATE INDEX IF NOT EXISTS idx_knowledge_proposals_status
                    ON knowledge_proposals (status, created_at);

                CREATE TABLE IF NOT EXISTS sessions (
                    session_id TEXT PRIMARY KEY,
                    session_key TEXT NOT NULL UNIQUE,
                    platform TEXT NOT NULL,
                    shop_id TEXT NOT NULL,
                    account_id TEXT NOT NULL,
                    conversation_id TEXT NOT NULL,
                    state TEXT NOT NULL,
                    revision INTEGER NOT NULL DEFAULT 0,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    payload TEXT NOT NULL DEFAULT '{}'
                );
                CREATE UNIQUE INDEX IF NOT EXISTS uq_sessions_business_identity
                    ON sessions (platform, shop_id, account_id, conversation_id);
                CREATE INDEX IF NOT EXISTS idx_sessions_last_seen
                    ON sessions (last_seen_at DESC);

                CREATE TABLE IF NOT EXISTS session_messages (
                    event_id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    source_message_id TEXT,
                    occurred_at TEXT NOT NULL,
                    actor_type TEXT,
                    actor_id TEXT,
                    message_type TEXT,
                    text TEXT,
                    attachments_json TEXT NOT NULL DEFAULT '[]',
                    payload TEXT NOT NULL DEFAULT '{}',
                    trace_id TEXT,
                    created_at TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_session_messages_session_time
                    ON session_messages (session_id, occurred_at);
                CREATE INDEX IF NOT EXISTS idx_session_messages_source
                    ON session_messages (session_id, source_message_id);

                CREATE TABLE IF NOT EXISTS event_processing (
                    event_id TEXT NOT NULL,
                    handler TEXT NOT NULL,
                    status TEXT NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0,
                    last_error TEXT,
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (event_id, handler)
                );

                CREATE TABLE IF NOT EXISTS event_dead_letters (
                    event_id TEXT PRIMARY KEY,
                    payload TEXT NOT NULL,
                    error_code TEXT NOT NULL,
                    error_message TEXT NOT NULL,
                    failed_at TEXT NOT NULL,
                    replay_attempts INTEGER NOT NULL DEFAULT 0
                );

                CREATE TABLE IF NOT EXISTS audit_logs (
                    audit_id TEXT PRIMARY KEY,
                    actor TEXT NOT NULL,
                    action TEXT NOT NULL,
                    object_type TEXT NOT NULL,
                    object_id TEXT NOT NULL,
                    details TEXT NOT NULL DEFAULT '{}',
                    created_at TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS focus_history (
                    entry_id TEXT PRIMARY KEY,
                    agent_id TEXT,
                    session_key TEXT,
                    state TEXT NOT NULL,
                    detail TEXT,
                    occurred_at TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_focus_history_occurred
                    ON focus_history (occurred_at DESC);

                CREATE TABLE IF NOT EXISTS decisions (
                    decision_id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    input_revision INTEGER NOT NULL,
                    policy_version TEXT NOT NULL,
                    status TEXT NOT NULL,
                    result TEXT NOT NULL,
                    trace_id TEXT,
                    created_at TEXT NOT NULL
                );
                CREATE UNIQUE INDEX IF NOT EXISTS uq_decision_input
                    ON decisions (session_id, input_revision, policy_version);

                CREATE TABLE IF NOT EXISTS overlay_pushes (
                    push_id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    session_key TEXT NOT NULL,
                    decision_id TEXT,
                    sequence INTEGER NOT NULL,
                    payload TEXT NOT NULL,
                    expires_at TEXT,
                    created_at TEXT NOT NULL,
                    acknowledged_at TEXT
                );
                CREATE INDEX IF NOT EXISTS idx_overlay_pushes_session_seq
                    ON overlay_pushes (session_id, sequence);

                CREATE TABLE IF NOT EXISTS session_push_counters (
                    session_id TEXT PRIMARY KEY,
                    value INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS overlay_actions (
                    action_id TEXT PRIMARY KEY,
                    push_id TEXT NOT NULL,
                    action TEXT NOT NULL,
                    before_hash TEXT,
                    after_hash TEXT,
                    payload TEXT NOT NULL DEFAULT '{}',
                    created_at TEXT NOT NULL
                );
                """
            )
            # Existing databases start from their current high-water marks so
            # deleting old push rows can never reuse a sequence later.
            self._connection.execute(
                """
                INSERT OR IGNORE INTO session_push_counters (session_id, value)
                SELECT session_id, COALESCE(MAX(sequence), 0)
                FROM overlay_pushes
                GROUP BY session_id
                """
            )
            self._migrate_platform_events()
            self._migrate_conversations()
            self._migrate_knowledge_units()
            self._migrate_trace_columns()
            self._backfill_knowledge_keys()

    def _migrate_trace_columns(self) -> None:
        for table in ("session_messages", "decisions"):
            columns = {row[1] for row in self._connection.execute(f"PRAGMA table_info({table})").fetchall()}
            if "trace_id" not in columns:
                self._connection.execute(f"ALTER TABLE {table} ADD COLUMN trace_id TEXT")

    def _migrate_platform_events(self) -> None:
        columns = {row[1] for row in self._connection.execute("PRAGMA table_info(platform_events)").fetchall()}
        additions = {
            "schema_version": "TEXT",
            "message_type": "TEXT",
            "producer": "TEXT",
            "producer_instance": "TEXT",
            "trace_id": "TEXT",
            "sequence": "INTEGER",
            "idempotency_key": "TEXT",
            "dedup_key": "TEXT",
            "account_id": "TEXT",
            "session_id": "TEXT",
            "session_key": "TEXT",
            "received_at": "TEXT",
            "processed_at": "TEXT",
            "status": "TEXT",
        }
        for column, kind in additions.items():
            if column not in columns:
                self._connection.execute(f"ALTER TABLE platform_events ADD COLUMN {column} {kind}")
        self._connection.execute("UPDATE platform_events SET status = 'done' WHERE status IS NULL")
        self._connection.execute(
            "CREATE INDEX IF NOT EXISTS idx_events_session_time ON platform_events (session_id, occurred_at)"
        )
        self._connection.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS uq_platform_events_dedup_key "
            "ON platform_events (dedup_key) WHERE dedup_key IS NOT NULL"
        )
        self._connection.execute(
            "CREATE INDEX IF NOT EXISTS idx_platform_events_status ON platform_events (status)"
        )

    def _migrate_conversations(self) -> None:
        columns = {row[1] for row in self._connection.execute("PRAGMA table_info(conversations)").fetchall()}
        if {"platform", "shop_id", "account_id"} <= columns:
            return
        rows = self._connection.execute(
            "SELECT conversation_id, revision, payload FROM conversations"
        ).fetchall()
        self._connection.execute("ALTER TABLE conversations RENAME TO conversations_legacy")
        self._connection.execute(
            """
            CREATE TABLE conversations (
                platform TEXT NOT NULL DEFAULT '',
                shop_id TEXT NOT NULL DEFAULT '',
                account_id TEXT NOT NULL DEFAULT '',
                conversation_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                payload TEXT NOT NULL,
                PRIMARY KEY (platform, shop_id, account_id, conversation_id)
            )
            """
        )
        for row in rows:
            try:
                payload = json.loads(row["payload"])
            except (TypeError, json.JSONDecodeError):
                payload = {}
            if not isinstance(payload, dict):
                payload = {}
            platform = str(payload.get("platform") or "")
            shop_id = str(payload.get("shop_id") or "")
            account_id = str(payload.get("operator_account") or "")
            self._connection.execute(
                """
                INSERT OR REPLACE INTO conversations
                    (platform, shop_id, account_id, conversation_id, revision, payload)
                VALUES (?, ?, ?, ?, ?, ?)
                """,
                (
                    platform,
                    shop_id,
                    account_id,
                    str(row["conversation_id"] or ""),
                    int(row["revision"] or 0),
                    json.dumps(payload, ensure_ascii=False),
                ),
            )
        self._connection.execute("DROP TABLE conversations_legacy")

    def _migrate_knowledge_units(self) -> None:
        columns = {row[1] for row in self._connection.execute("PRAGMA table_info(knowledge_units)").fetchall()}
        if "source_key" not in columns:
            self._connection.execute("ALTER TABLE knowledge_units ADD COLUMN source_key TEXT")
        self._connection.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS uq_knowledge_tenant_source "
            "ON knowledge_units (tenant_id, source_key) WHERE source_key IS NOT NULL"
        )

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

    @staticmethod
    def _knowledge_content_fingerprint(unit: KnowledgeUnit) -> str:
        """Semantic fingerprint excluding status/version/timestamps for idempotency."""

        raw = unit.model_dump(
            mode="json", exclude={"version", "created_at", "status", "source_key", "knowledge_id"}
        )
        return hashlib.sha256(
            json.dumps(raw, sort_keys=True, ensure_ascii=False).encode("utf-8")
        ).hexdigest()

    def add_knowledge(self, unit: KnowledgeUnit) -> KnowledgeUnit:
        """Insert or version a knowledge unit.

        Identical content (ignoring status/timestamps) never bumps ``version`` or
        rewrites the row. Status-only changes update ``status`` while keeping the
        content version. Content changes archive prior versions in
        ``knowledge_history`` and increment the version by exactly one.
        """

        if not unit.source_key:
            parts = [unit.kind, unit.title, unit.trigger, unit.content, unit.notes]
            if unit.shop_ids:
                parts.append("shops:" + ",".join(unit.shop_ids))
            if unit.product_ids:
                parts.append("products:" + ",".join(unit.product_ids))
            raw = "\n".join(parts)
            unit = unit.model_copy(update={"source_key": self._semantic_key(unit.tenant_id, raw)})
        fingerprint = self._knowledge_content_fingerprint(unit)
        with self._write():
            previous: KnowledgeUnit | None = None
            if unit.source_key:
                row = self._connection.execute(
                    "SELECT knowledge_id, payload FROM knowledge_units WHERE tenant_id = ? AND source_key = ?",
                    (unit.tenant_id, unit.source_key),
                ).fetchone()
                if row:
                    try:
                        candidate = KnowledgeUnit.model_validate_json(row["payload"])
                        if self._knowledge_content_fingerprint(candidate) == fingerprint:
                            previous = candidate
                            version = candidate.version
                        else:
                            previous = candidate
                            version = candidate.version + 1
                        unit = unit.model_copy(
                            update={
                                "knowledge_id": candidate.knowledge_id,
                                "version": version,
                                "created_at": candidate.created_at if version == candidate.version else unit.created_at,
                            }
                        )
                    except ValueError:
                        unit = unit.model_copy(update={"knowledge_id": row["knowledge_id"]})
            if previous is not None and unit.version == previous.version and self._knowledge_content_fingerprint(previous) == fingerprint:
                if previous.status == unit.status and previous.model_dump(mode="json") == unit.model_dump(mode="json"):
                    return previous
                # Status transition only (e.g. draft -> published): keep version.
                unit = unit.model_copy(update={"version": previous.version})
            payload_json = unit.model_dump_json()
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
                    payload_json,
                ),
            )
            self._connection.execute(
                """
                INSERT OR REPLACE INTO knowledge_history
                    (knowledge_id, version, tenant_id, status, payload, recorded_at)
                VALUES (?, ?, ?, ?, ?, ?)
                """,
                (unit.knowledge_id, unit.version, unit.tenant_id, unit.status, payload_json, _utc_now().isoformat()),
            )
        return unit

    def get_knowledge_history(self, knowledge_id: str) -> list[KnowledgeUnit]:
        """Return all recorded versions of one knowledge unit, oldest first."""

        with self._lock:
            rows = self._connection.execute(
                "SELECT payload FROM knowledge_history WHERE knowledge_id = ? ORDER BY version ASC",
                (knowledge_id,),
            ).fetchall()
        items: list[KnowledgeUnit] = []
        for row in rows:
            try:
                items.append(KnowledgeUnit.model_validate_json(row["payload"]))
            except ValueError:
                continue
        return items

    def knowledge_snapshot_id(self, tenant_id: str = "default") -> str:
        """Return a content-addressed snapshot id for published tenant knowledge."""

        with self._write():
            rows = self._connection.execute(
                "SELECT knowledge_id, payload FROM knowledge_units WHERE tenant_id = ? AND status = 'published' ORDER BY knowledge_id",
                (tenant_id,),
            ).fetchall()
            digest = hashlib.sha256()
            ids: list[str] = []
            for row in rows:
                payload = json.loads(row["payload"])
                digest.update(f"{row['knowledge_id']}:{payload.get('version', 1)}\n".encode())
                ids.append(str(row["knowledge_id"]))
            snapshot_id = f"snap_{digest.hexdigest()[:20]}"
            self._connection.execute(
                "INSERT OR IGNORE INTO knowledge_snapshots (snapshot_id, tenant_id, unit_count, payload, created_at) VALUES (?, ?, ?, ?, ?)",
                (snapshot_id, tenant_id, len(ids), json.dumps(ids), _utc_now().isoformat()),
            )
        return snapshot_id

    def get_session_payload(self, session_id: str) -> dict[str, Any]:
        """Read session payload without acquiring a write transaction."""

        with self._lock:
            row = self._connection.execute(
                "SELECT payload FROM sessions WHERE session_id = ?", (session_id,)
            ).fetchone()
        if row is None or not row["payload"]:
            return {}
        try:
            parsed = json.loads(row["payload"])
        except ValueError:
            return {}
        return parsed if isinstance(parsed, dict) else {}

    def list_knowledge(
        self,
        tenant_id: str = "default",
        status: str | None = None,
        *,
        shop_id: str | None = None,
        product_ids: list[str] | None = None,
    ) -> list[KnowledgeUnit]:
        """List knowledge units for a tenant, optionally scoped to shop/products."""

        query = "SELECT payload FROM knowledge_units WHERE tenant_id = ?"
        params: list[Any] = [tenant_id]
        if status:
            query += " AND status = ?"
            params.append(status)
        query += " ORDER BY created_at, knowledge_id"
        with self._lock:
            rows = self._connection.execute(query, params).fetchall()
        wanted_products = set(product_ids or []) if product_ids is not None else None
        items: list[KnowledgeUnit] = []
        seen: set[str] = set()
        for row in rows:
            try:
                item = KnowledgeUnit.model_validate_json(row["payload"])
            except ValueError:
                continue
            if shop_id and item.shop_ids and shop_id not in item.shop_ids:
                continue
            if (
                wanted_products is not None
                and item.product_ids
                and (not wanted_products or not wanted_products.intersection(item.product_ids))
            ):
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

        with self._write():
            self._connection.execute(
                "INSERT OR REPLACE INTO runtime_settings (setting_key, setting_value) VALUES (?, ?)",
                (key, value),
            )

    def save_llm_endpoint(self, endpoint: dict[str, Any]) -> dict[str, Any]:
        """Insert or update a multi-endpoint LLM routing entry."""

        from datetime import UTC, datetime

        now = datetime.now(UTC).isoformat()
        endpoint = {**endpoint, "created_at": endpoint.get("created_at") or now, "updated_at": now}
        with self._write():
            self._connection.execute(
                """
                INSERT OR REPLACE INTO llm_endpoints (
                    endpoint_id, name, provider, base_url, model, capabilities_json,
                    priority, max_concurrency, timeout_ms, privacy_class, enabled,
                    api_key_env, created_at, updated_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    endpoint["endpoint_id"],
                    endpoint["name"],
                    endpoint["provider"],
                    endpoint["base_url"],
                    endpoint["model"],
                    json.dumps(endpoint.get("capabilities", []), ensure_ascii=False),
                    int(endpoint.get("priority", 100)),
                    int(endpoint.get("max_concurrency", 1)),
                    int(endpoint.get("timeout_ms", 8000)),
                    endpoint.get("privacy_class", "local"),
                    1 if endpoint.get("enabled", True) else 0,
                    endpoint.get("api_key_env"),
                    endpoint["created_at"],
                    endpoint["updated_at"],
                ),
            )
        return self.get_llm_endpoint(endpoint["endpoint_id"]) or endpoint

    def get_llm_endpoint(self, endpoint_id: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._connection.execute(
                "SELECT * FROM llm_endpoints WHERE endpoint_id = ?", (endpoint_id,)
            ).fetchone()
        return self._llm_endpoint_dict(row) if row else None

    def list_llm_endpoints(self, *, enabled_only: bool = False) -> list[dict[str, Any]]:
        query = "SELECT * FROM llm_endpoints"
        if enabled_only:
            query += " WHERE enabled = 1"
        query += " ORDER BY priority, endpoint_id"
        with self._lock:
            rows = self._connection.execute(query).fetchall()
        return [self._llm_endpoint_dict(row) for row in rows]

    def delete_llm_endpoint(self, endpoint_id: str) -> bool:
        with self._write():
            cursor = self._connection.execute("DELETE FROM llm_endpoints WHERE endpoint_id = ?", (endpoint_id,))
        return cursor.rowcount == 1

    @staticmethod
    def _llm_endpoint_dict(row: sqlite3.Row) -> dict[str, Any]:
        item = _row_dict(row) or {}
        item["enabled"] = bool(item.get("enabled"))
        item["capabilities"] = json.loads(item.get("capabilities_json") or "[]")
        return item

    def record_llm_call(
        self,
        *,
        endpoint_id: str | None,
        purpose: str,
        status: str,
        latency_ms: float,
        response_chars: int = 0,
        error_code: str | None = None,
    ) -> None:
        from datetime import UTC, datetime
        from uuid import uuid4

        with self._write():
            self._connection.execute(
                """
                INSERT INTO llm_calls (
                    call_id, endpoint_id, purpose, status, latency_ms, response_chars, error_code, created_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    f"call_{uuid4().hex}",
                    endpoint_id,
                    purpose,
                    status,
                    latency_ms,
                    response_chars,
                    error_code,
                    datetime.now(UTC).isoformat(),
                ),
            )

    def list_llm_calls(self, limit: int = 100) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._connection.execute(
                "SELECT * FROM llm_calls ORDER BY created_at DESC, rowid DESC LIMIT ?", (limit,)
            ).fetchall()
        return [_row_dict(row) or {} for row in rows]

    def get_knowledge(self, knowledge_id: str) -> KnowledgeUnit | None:
        """Get a knowledge unit by stable ID."""

        with self._lock:
            row = self._connection.execute(
                "SELECT payload FROM knowledge_units WHERE knowledge_id = ?", (knowledge_id,)
            ).fetchone()
        return KnowledgeUnit.model_validate_json(row["payload"]) if row else None

    def find_knowledge_by_source_key(self, tenant_id: str, source_key: str) -> KnowledgeUnit | None:
        """Get a knowledge unit by tenant and stable source key."""

        with self._lock:
            row = self._connection.execute(
                "SELECT payload FROM knowledge_units WHERE tenant_id = ? AND source_key = ?",
                (tenant_id, source_key),
            ).fetchone()
        return KnowledgeUnit.model_validate_json(row["payload"]) if row else None

    def save_knowledge_proposal(self, proposal: dict[str, Any]) -> dict[str, Any]:
        """Persist one knowledge proposal."""

        with self._write():
            self._connection.execute(
                """
                INSERT INTO knowledge_proposals (
                    proposal_id, tenant_id, operation, status, base_knowledge_id,
                    proposed_payload, reason, evidence_event_ids, expected_version,
                    created_at, decided_at, decided_by
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    proposal["proposal_id"],
                    proposal["tenant_id"],
                    proposal["operation"],
                    proposal["status"],
                    proposal.get("base_knowledge_id"),
                    json.dumps(proposal["proposed_payload"], ensure_ascii=False),
                    proposal.get("reason", ""),
                    json.dumps(proposal.get("evidence_event_ids", []), ensure_ascii=False),
                    proposal.get("expected_version"),
                    proposal["created_at"],
                    proposal.get("decided_at"),
                    proposal.get("decided_by"),
                ),
            )
        return proposal

    def get_knowledge_proposal(self, proposal_id: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._connection.execute(
                "SELECT * FROM knowledge_proposals WHERE proposal_id = ?", (proposal_id,)
            ).fetchone()
        return _row_dict(row)

    def list_knowledge_proposals(self, status: str | None = None, limit: int = 100) -> list[dict[str, Any]]:
        query = "SELECT * FROM knowledge_proposals"
        params: list[Any] = []
        if status:
            query += " WHERE status = ?"
            params.append(status)
        query += " ORDER BY created_at DESC LIMIT ?"
        params.append(limit)
        with self._lock:
            rows = self._connection.execute(query, params).fetchall()
        return [_row_dict(row) or {} for row in rows]

    def update_knowledge_proposal_status(
        self,
        proposal_id: str,
        status: str,
        *,
        decided_by: str,
        applied_knowledge_id: str | None = None,
    ) -> dict[str, Any] | None:
        with self._write():
            self._connection.execute(
                """
                UPDATE knowledge_proposals
                SET status = ?, decided_at = ?, decided_by = ?
                WHERE proposal_id = ?
                """,
                (status, _utc_now().isoformat(), decided_by, proposal_id),
            )
        proposal = self.get_knowledge_proposal(proposal_id)
        if proposal and applied_knowledge_id:
            # Keep the review result linked in the proposed object for the console.
            payload = json.loads(proposal["proposed_payload"])
            payload["applied_knowledge_id"] = applied_knowledge_id
            with self._write():
                self._connection.execute(
                    "UPDATE knowledge_proposals SET proposed_payload = ? WHERE proposal_id = ?",
                    (json.dumps(payload, ensure_ascii=False), proposal_id),
                )
            proposal = self.get_knowledge_proposal(proposal_id)
        return proposal

    def save_event(self, event: PlatformEvent) -> bool:
        """Save a legacy event and return whether it was newly inserted."""

        with self._write():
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

    def save_standard_event(
        self,
        envelope: dict[str, Any],
        *,
        dedup_key: str | None,
        account_id: str | None,
        occurred_at: str,
    ) -> tuple[bool, str | None]:
        """Save a v1 event and return (inserted, existing_event_id)."""

        event_id = str(envelope["event_id"])
        payload = envelope.get("payload") or {}
        with self._write():
            existing = self._connection.execute(
                "SELECT event_id FROM platform_events WHERE event_id = ?", (event_id,)
            ).fetchone()
            if existing:
                return False, str(existing["event_id"])
            if dedup_key:
                existing = self._connection.execute(
                    "SELECT event_id FROM platform_events WHERE dedup_key = ?", (dedup_key,)
                ).fetchone()
                if existing:
                    return False, str(existing["event_id"])
            now = _utc_now().isoformat()
            self._connection.execute(
                """
                INSERT INTO platform_events (
                    event_id, platform, shop_id, conversation_id, occurred_at, payload,
                    schema_version, message_type, producer, producer_instance, trace_id,
                    sequence, idempotency_key, dedup_key, account_id, received_at, status
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending')
                """,
                (
                    event_id,
                    str(payload.get("platform") or ""),
                    str(payload.get("shop_id") or ""),
                    str(payload.get("conversation_id") or ""),
                    occurred_at,
                    json.dumps(envelope, ensure_ascii=False),
                    str(envelope.get("schema_version") or "1.0"),
                    str(envelope.get("message_type") or ""),
                    str(envelope.get("producer") or ""),
                    str(envelope.get("producer_instance") or ""),
                    str(envelope.get("trace_id") or ""),
                    int(envelope.get("sequence") or 0),
                    str(envelope.get("idempotency_key") or ""),
                    dedup_key,
                    account_id,
                    now,
                ),
            )
            return True, None

    def get_event_row(self, event_id: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._connection.execute(
                "SELECT * FROM platform_events WHERE event_id = ?", (event_id,)
            ).fetchone()
        return _row_dict(row)

    def get_event_status(self, event_id: str) -> str | None:
        row = self.get_event_row(event_id)
        return str(row["status"]) if row else None

    def set_event_status(self, event_id: str, status: str, error: str | None = None) -> None:
        with self._write():
            self._connection.execute(
                """
                UPDATE platform_events
                SET status = ?, processed_at = CASE WHEN ? = 'done' THEN ? ELSE processed_at END
                WHERE event_id = ?
                """,
                (status, status, _utc_now().isoformat(), event_id),
            )
            if error is not None:
                self._connection.execute(
                    """
                    INSERT INTO event_processing (event_id, handler, status, attempts, last_error, updated_at)
                    VALUES (?, 'standard_v1', ?, 1, ?, ?)
                    ON CONFLICT(event_id, handler) DO UPDATE SET
                        status = excluded.status,
                        attempts = event_processing.attempts + 1,
                        last_error = excluded.last_error,
                        updated_at = excluded.updated_at
                    """,
                    (event_id, status, error, _utc_now().isoformat()),
                )

    def bind_event_session(self, event_id: str, session_id: str, session_key: str) -> None:
        """Bind a stored event to its resolved canonical session."""

        with self._write():
            self._connection.execute(
                "UPDATE platform_events SET session_id = ?, session_key = ? WHERE event_id = ?",
                (session_id, session_key, event_id),
            )

    def save_dead_letter(
        self, event_id: str, payload: dict[str, Any], error_code: str, error_message: str
    ) -> None:
        with self._write():
            self._connection.execute(
                """
                INSERT INTO event_dead_letters (event_id, payload, error_code, error_message, failed_at)
                VALUES (?, ?, ?, ?, ?)
                ON CONFLICT(event_id) DO UPDATE SET
                    payload = excluded.payload,
                    error_code = excluded.error_code,
                    error_message = excluded.error_message,
                    failed_at = excluded.failed_at
                """,
                (
                    event_id,
                    json.dumps(payload, ensure_ascii=False),
                    error_code,
                    error_message,
                    _utc_now().isoformat(),
                ),
            )

    def list_dead_letters(self, limit: int = 100) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._connection.execute(
                "SELECT * FROM event_dead_letters ORDER BY failed_at DESC LIMIT ?", (limit,)
            ).fetchall()
        return [_row_dict(row) or {} for row in rows]

    def get_dead_letter(self, event_id: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._connection.execute(
                "SELECT * FROM event_dead_letters WHERE event_id = ?", (event_id,)
            ).fetchone()
        return _row_dict(row)

    def delete_dead_letter(self, event_id: str) -> None:
        with self._write():
            self._connection.execute("DELETE FROM event_dead_letters WHERE event_id = ?", (event_id,))

    def increment_dead_letter_replay(self, event_id: str) -> None:
        with self._write():
            self._connection.execute(
                "UPDATE event_dead_letters SET replay_attempts = replay_attempts + 1 WHERE event_id = ?",
                (event_id,),
            )

    def create_session(
        self,
        *,
        session_id: str,
        session_key: str,
        platform: str,
        shop_id: str,
        account_id: str,
        conversation_id: str,
        state: str,
        payload: dict[str, Any],
    ) -> None:
        now = _utc_now().isoformat()
        with self._write():
            self._connection.execute(
                """
                INSERT INTO sessions (
                    session_id, session_key, platform, shop_id, account_id, conversation_id,
                    state, revision, first_seen_at, last_seen_at, payload
                ) VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?)
                """,
                (
                    session_id,
                    session_key,
                    platform,
                    shop_id,
                    account_id,
                    conversation_id,
                    state,
                    now,
                    now,
                    json.dumps(payload, ensure_ascii=False),
                ),
            )

    def get_session(self, session_id: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._connection.execute("SELECT * FROM sessions WHERE session_id = ?", (session_id,)).fetchone()
        return _row_dict(row)

    def get_session_by_identity(
        self, platform: str, shop_id: str, account_id: str, conversation_id: str
    ) -> dict[str, Any] | None:
        with self._lock:
            row = self._connection.execute(
                """
                SELECT * FROM sessions
                WHERE platform = ? AND shop_id = ? AND account_id = ? AND conversation_id = ?
                """,
                (platform, shop_id, account_id, conversation_id),
            ).fetchone()
        return _row_dict(row)

    def find_sessions(
        self, platform: str, shop_id: str, *, conversation_id: str | None = None, account_id: str | None = None
    ) -> list[dict[str, Any]]:
        query = "SELECT * FROM sessions WHERE platform = ? AND shop_id = ?"
        params: list[Any] = [platform, shop_id]
        if conversation_id is not None:
            query += " AND conversation_id = ?"
            params.append(conversation_id)
        if account_id is not None:
            query += " AND account_id = ?"
            params.append(account_id)
        query += " ORDER BY last_seen_at DESC LIMIT 20"
        with self._lock:
            rows = self._connection.execute(query, params).fetchall()
        return [_row_dict(row) or {} for row in rows]

    def list_sessions(self, limit: int = 100) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._connection.execute(
                """
                SELECT s.*,
                       COALESCE((
                           SELECT MAX(p.sequence)
                           FROM overlay_pushes p
                           WHERE p.session_id = s.session_id
                       ), 0) AS latest_push_sequence
                FROM sessions s
                ORDER BY s.last_seen_at DESC
                LIMIT ?
                """,
                (limit,),
            ).fetchall()
        return [_row_dict(row) or {} for row in rows]

    def find_sessions_by_participant(
        self, platform: str, shop_id: str, participant_id: str, limit: int = 20
    ) -> list[dict[str, Any]]:
        """Find sessions where an actor_id (normally a buyer) has appeared."""

        with self._lock:
            rows = self._connection.execute(
                """
                SELECT s.*,
                       COALESCE((
                           SELECT MAX(p.sequence)
                           FROM overlay_pushes p
                           WHERE p.session_id = s.session_id
                       ), 0) AS latest_push_sequence
                FROM sessions s
                WHERE s.platform = ? AND s.shop_id = ?
                  AND EXISTS (
                      SELECT 1 FROM session_messages m
                      WHERE m.session_id = s.session_id AND m.actor_id = ?
                  )
                ORDER BY s.last_seen_at DESC
                LIMIT ?
                """,
                (platform, shop_id, participant_id, limit),
            ).fetchall()
        return [_row_dict(row) or {} for row in rows]

    def find_sessions_by_message_text(
        self, platform: str, shop_id: str, text: str, limit: int = 20
    ) -> list[dict[str, Any]]:
        """Find sessions containing a message similar to a UI-visible text hint."""

        needle = (text or "").strip()
        if len(needle) < 2:
            return []
        with self._lock:
            rows = self._connection.execute(
                """
                SELECT s.*,
                       COALESCE((
                           SELECT MAX(p.sequence)
                           FROM overlay_pushes p
                           WHERE p.session_id = s.session_id
                       ), 0) AS latest_push_sequence
                FROM sessions s
                WHERE s.platform = ? AND s.shop_id = ?
                  AND EXISTS (
                      SELECT 1 FROM session_messages m
                      WHERE m.session_id = s.session_id AND m.text LIKE ?
                  )
                ORDER BY s.last_seen_at DESC
                LIMIT ?
                """,
                (platform, shop_id, f"%{needle}%", limit),
            ).fetchall()
        return [_row_dict(row) or {} for row in rows]

    def find_sessions_with_push_sequence(
        self, platform: str, shop_id: str, conversation_id: str, limit: int = 20
    ) -> list[dict[str, Any]]:
        """Find canonical sessions by conversation identity, with overlay cursors."""

        with self._lock:
            rows = self._connection.execute(
                """
                SELECT s.*,
                       COALESCE((
                           SELECT MAX(p.sequence)
                           FROM overlay_pushes p
                           WHERE p.session_id = s.session_id
                       ), 0) AS latest_push_sequence
                FROM sessions s
                WHERE s.platform = ? AND s.shop_id = ? AND s.conversation_id = ?
                ORDER BY s.last_seen_at DESC
                LIMIT ?
                """,
                (platform, shop_id, conversation_id, limit),
            ).fetchall()
        return [_row_dict(row) or {} for row in rows]

    def latest_overlay_push(self, session_id: str) -> dict[str, Any] | None:
        """Return the newest persisted push for one session."""

        with self._lock:
            row = self._connection.execute(
                """
                SELECT * FROM overlay_pushes
                WHERE session_id = ?
                ORDER BY sequence DESC
                LIMIT 1
                """,
                (session_id,),
            ).fetchone()
        item = _row_dict(row)
        if not item:
            return None
        if isinstance(item.get("payload"), str):
            item["payload"] = json.loads(item["payload"])
        payload = item.get("payload")
        if isinstance(payload, dict):
            payload["push_id"] = item.get("push_id")
            payload["session_id"] = item.get("session_id")
            payload["session_key"] = item.get("session_key")
            payload["decision_id"] = item.get("decision_id")
            payload["sequence"] = item.get("sequence")
            payload["expires_at"] = item.get("expires_at")
        return item

    def latest_customer_session_message(self, session_id: str) -> dict[str, Any] | None:
        """Return the newest customer message; used to detect stale advice."""

        with self._lock:
            row = self._connection.execute(
                """
                SELECT * FROM session_messages
                WHERE session_id = ? AND actor_type = 'customer'
                ORDER BY occurred_at DESC, event_id DESC
                LIMIT 1
                """,
                (session_id,),
            ).fetchone()
        return _row_dict(row)

    def latest_session_message(self, session_id: str) -> dict[str, Any] | None:
        """Return the newest stored message for one session."""

        with self._lock:
            row = self._connection.execute(
                """
                SELECT * FROM session_messages
                WHERE session_id = ?
                ORDER BY occurred_at DESC, event_id DESC
                LIMIT 1
                """,
                (session_id,),
            ).fetchone()
        return _row_dict(row)

    def list_recent_session_cache(self, limit: int = 100) -> list[dict[str, Any]]:
        """Return recent sessions with their newest recommendation and message.

        The overlay keeps this snapshot locally so a session switch can render a
        cached reply immediately, then reconcile using monotonic sequences.
        """

        items: list[dict[str, Any]] = []
        for session in self.list_sessions(limit):
            session_id = str(session.get("session_id") or "")
            push = self.latest_overlay_push(session_id)
            message = self.latest_session_message(session_id)
            customer_message = (
                message
                if message and message.get("actor_type") == "customer"
                else self.latest_customer_session_message(session_id)
            )

            def _time(value: Any) -> datetime | None:
                if not value:
                    return None
                try:
                    parsed = datetime.fromisoformat(str(value).replace("Z", "+00:00"))
                    return parsed if parsed.tzinfo else parsed.replace(tzinfo=UTC)
                except ValueError:
                    return None

            customer_at = _time(customer_message.get("occurred_at")) if customer_message else None
            push_at = _time(push.get("created_at")) if push else None
            recommendation_pending = bool(customer_at and (push_at is None or customer_at > push_at))
            push_payload = push.get("payload") if push else None
            decision = push_payload.get("decision") if isinstance(push_payload, dict) else None
            items.append(
                {
                    "session_id": session_id,
                    "session_key": session.get("session_key"),
                    "platform": session.get("platform"),
                    "shop_id": session.get("shop_id"),
                    "account_id": session.get("account_id"),
                    "conversation_id": session.get("conversation_id"),
                    "state": session.get("state"),
                    "revision": int(session.get("revision") or 0),
                    "last_seen_at": session.get("last_seen_at"),
                    "latest_push_sequence": int(session.get("latest_push_sequence") or 0),
                    "latest_push": push_payload,
                    "latest_push_created_at": push.get("created_at") if push else None,
                    "latest_push_context_revision": (
                        int(decision.get("context_revision") or 0)
                        if isinstance(decision, dict)
                        else 0
                    ),
                    "latest_message": (
                        {
                            "event_id": message.get("event_id"),
                            "occurred_at": message.get("occurred_at"),
                            "actor_type": message.get("actor_type"),
                            "actor_id": message.get("actor_id"),
                            "message_type": message.get("message_type"),
                            "text": message.get("text"),
                        }
                        if message
                        else None
                    ),
                    "latest_customer_message": (
                        {
                            "event_id": customer_message.get("event_id"),
                            "occurred_at": customer_message.get("occurred_at"),
                            "actor_id": customer_message.get("actor_id"),
                            "text": customer_message.get("text"),
                        }
                        if customer_message
                        else None
                    ),
                    "recommendation_pending": recommendation_pending,
                }
            )
        return items

    def touch_session(self, session_id: str) -> None:
        with self._write():
            self._connection.execute(
                "UPDATE sessions SET last_seen_at = ? WHERE session_id = ?",
                (_utc_now().isoformat(), session_id),
            )

    def update_session_state(self, session_id: str, state: str) -> None:
        with self._write():
            self._connection.execute("UPDATE sessions SET state = ? WHERE session_id = ?", (state, session_id))

    def get_session_by_key(self, session_key: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._connection.execute(
                "SELECT * FROM sessions WHERE session_key = ?", (session_key,)
            ).fetchone()
        return _row_dict(row)

    def promote_session_identity(
        self,
        session_id: str,
        *,
        conversation_id: str,
        session_key: str,
        payload: dict[str, Any],
    ) -> bool:
        """Promote a provisional session to a real conversation in place.

        Keeping the internal session_id preserves session_messages, decisions and
        revision continuity while rebinding the external identity.
        """

        with self._write():
            owner = self._connection.execute(
                "SELECT session_id FROM sessions WHERE session_key = ?", (session_key,)
            ).fetchone()
            if owner is not None and str(owner["session_id"]) != session_id:
                return False
            updated = self._connection.execute(
                """
                UPDATE sessions
                SET conversation_id = ?, session_key = ?, state = 'active', payload = ?
                WHERE session_id = ? AND state = 'provisional'
                """,
                (conversation_id, session_key, json.dumps(payload, ensure_ascii=False), session_id),
            )
            if updated.rowcount != 1:
                return False
            self._connection.execute(
                "UPDATE overlay_pushes SET session_key = ? WHERE session_id = ?",
                (session_key, session_id),
            )
            self._connection.execute(
                "UPDATE platform_events SET session_key = ? WHERE session_id = ?",
                (session_key, session_id),
            )
            return True

    def merge_session_payload(self, session_id: str, patch: dict[str, Any]) -> dict[str, Any]:
        """Shallow-merge keys into sessions.payload under the store lock."""

        with self._write():
            row = self._connection.execute(
                "SELECT payload FROM sessions WHERE session_id = ?", (session_id,)
            ).fetchone()
            current: dict[str, Any] = {}
            if row is not None and row["payload"]:
                try:
                    parsed = json.loads(row["payload"])
                    if isinstance(parsed, dict):
                        current = parsed
                except ValueError:
                    current = {}
            current.update(patch)
            self._connection.execute(
                "UPDATE sessions SET payload = ? WHERE session_id = ?",
                (json.dumps(current, ensure_ascii=False), session_id),
            )
            return current

    def bump_session_revision(self, session_id: str, occurred_at: str | None = None) -> int:
        now = occurred_at or _utc_now().isoformat()
        with self._write():
            self._connection.execute(
                """
                UPDATE sessions
                SET revision = revision + 1,
                    last_seen_at = MAX(COALESCE(last_seen_at, ?), ?)
                WHERE session_id = ?
                """,
                (now, now, session_id),
            )
            row = self._connection.execute(
                "SELECT revision FROM sessions WHERE session_id = ?", (session_id,)
            ).fetchone()
        return int(row["revision"]) if row else 0

    def add_session_message(
        self,
        *,
        session_id: str,
        event_id: str,
        source_message_id: str | None,
        occurred_at: str,
        actor_type: str | None,
        actor_id: str | None,
        message_type: str,
        text: str | None,
        attachments: list[dict[str, Any]],
        payload: dict[str, Any],
        trace_id: str | None = None,
    ) -> bool:
        with self._write():
            existing = self._connection.execute(
                "SELECT 1 FROM session_messages WHERE event_id = ?", (event_id,)
            ).fetchone()
            if existing:
                return False
            self._connection.execute(
                """
                INSERT INTO session_messages (
                    event_id, session_id, source_message_id, occurred_at, actor_type, actor_id,
                    message_type, text, attachments_json, payload, trace_id, created_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    event_id,
                    session_id,
                    source_message_id,
                    occurred_at,
                    actor_type,
                    actor_id,
                    message_type,
                    text,
                    json.dumps(attachments, ensure_ascii=False),
                    json.dumps(payload, ensure_ascii=False),
                    trace_id,
                    _utc_now().isoformat(),
                ),
            )
            self._connection.execute(
                """
                UPDATE sessions
                SET revision = revision + 1,
                    last_seen_at = MAX(COALESCE(last_seen_at, ?), ?)
                WHERE session_id = ?
                """,
                (occurred_at, occurred_at, session_id),
            )
            return True

    def list_session_messages(self, session_id: str, limit: int = 100) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._connection.execute(
                """
                SELECT * FROM (
                    SELECT * FROM session_messages
                    WHERE session_id = ?
                    ORDER BY occurred_at DESC, event_id DESC
                    LIMIT ?
                )
                ORDER BY occurred_at, event_id
                """,
                (session_id, limit),
            ).fetchall()
        items: list[dict[str, Any]] = []
        for row in rows:
            item = _row_dict(row) or {}
            item["attachments"] = json.loads(item.get("attachments_json") or "[]")
            items.append(item)
        return items

    def list_session_messages_for_context(
        self, session_id: str, *, max_chars: int = 100_000, max_items: int = 2000
    ) -> list[dict[str, Any]]:
        """Return the newest raw messages within a character budget, in chronological order.

        Unlike ``list_session_messages`` this is not capped at 100 rows, so a
        long conversation can inject its full raw history up to the configured
        budget without silently dropping older turns.
        """

        with self._lock:
            rows = self._connection.execute(
                """
                SELECT * FROM session_messages
                WHERE session_id = ?
                ORDER BY occurred_at DESC, event_id DESC
                LIMIT ?
                """,
                (session_id, max_items),
            ).fetchall()
        items: list[dict[str, Any]] = []
        total = 0
        for row in rows:
            item = _row_dict(row) or {}
            attachments_json = item.get("attachments_json") or "[]"
            size = len(str(item.get("text") or "")) + len(attachments_json)
            if items and total + size > max_chars:
                break
            item["attachments"] = json.loads(attachments_json)
            items.append(item)
            total += size
        items.reverse()
        return items

    def list_session_messages_after_event(
        self, session_id: str, after_event_id: str | None, *, limit: int = 5000
    ) -> list[dict[str, Any]]:
        """Return all messages inserted after a watermark event, oldest first."""

        with self._lock:
            if after_event_id:
                rows = self._connection.execute(
                    """
                    SELECT * FROM session_messages
                    WHERE session_id = ? AND rowid > (
                        SELECT rowid FROM session_messages WHERE event_id = ? LIMIT 1
                    )
                    ORDER BY rowid ASC LIMIT ?
                    """,
                    (session_id, after_event_id, limit),
                ).fetchall()
            else:
                rows = self._connection.execute(
                    "SELECT * FROM session_messages WHERE session_id = ? ORDER BY rowid ASC LIMIT ?",
                    (session_id, limit),
                ).fetchall()
        items: list[dict[str, Any]] = []
        for row in rows:
            item = _row_dict(row) or {}
            item["attachments"] = json.loads(item.get("attachments_json") or "[]")
            items.append(item)
        return items

    def move_session_messages(self, source_session_id: str, target_session_id: str) -> None:
        with self._write():
            self._connection.execute(
                "UPDATE session_messages SET session_id = ? WHERE session_id = ?",
                (target_session_id, source_session_id),
            )
            self._connection.execute(
                "UPDATE sessions SET revision = (SELECT COUNT(*) FROM session_messages WHERE session_id = ?) "
                "WHERE session_id = ?",
                (target_session_id, target_session_id),
            )

    def delete_session(self, session_id: str) -> None:
        with self._write():
            self._connection.execute("DELETE FROM sessions WHERE session_id = ?", (session_id,))

    def add_audit(
        self,
        *,
        actor: str,
        action: str,
        object_type: str,
        object_id: str,
        details: dict[str, Any],
    ) -> None:
        from uuid import uuid4

        with self._write():
            self._connection.execute(
                """
                INSERT INTO audit_logs (audit_id, actor, action, object_type, object_id, details, created_at)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    f"audit_{uuid4().hex}",
                    actor,
                    action,
                    object_type,
                    object_id,
                    json.dumps(details, ensure_ascii=False),
                    _utc_now().isoformat(),
                ),
            )

    def save_decision(
        self,
        *,
        session_id: str,
        input_revision: int,
        policy_version: str,
        result: dict[str, Any],
        trace_id: str | None = None,
    ) -> dict[str, Any] | None:
        """Persist one idempotent decision for a session revision."""

        from uuid import uuid4

        with self._lock:
            existing = self._connection.execute(
                """
                SELECT * FROM decisions
                WHERE session_id = ? AND input_revision = ? AND policy_version = ?
                """,
                (session_id, input_revision, policy_version),
            ).fetchone()
            if existing:
                return _row_dict(existing)
        decision_id = f"dec_{uuid4().hex}"
        created_at = _utc_now().isoformat()
        try:
            with self._write():
                self._connection.execute(
                    """
                    INSERT INTO decisions (decision_id, session_id, input_revision, policy_version, status, result, trace_id, created_at)
                    VALUES (?, ?, ?, ?, 'completed', ?, ?, ?)
                    """,
                    (
                        decision_id,
                        session_id,
                        input_revision,
                        policy_version,
                        json.dumps(result, ensure_ascii=False),
                        trace_id,
                        created_at,
                    ),
                )
        except sqlite3.IntegrityError:
            with self._lock:
                existing = self._connection.execute(
                    """
                    SELECT * FROM decisions
                    WHERE session_id = ? AND input_revision = ? AND policy_version = ?
                    """,
                    (session_id, input_revision, policy_version),
                ).fetchone()
            return _row_dict(existing)
        return {
            "decision_id": decision_id,
            "session_id": session_id,
            "input_revision": input_revision,
            "policy_version": policy_version,
            "status": "completed",
            "result": json.dumps(result, ensure_ascii=False),
            "trace_id": trace_id,
            "created_at": created_at,
        }

    def list_decisions(self, session_id: str, limit: int = 100) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._connection.execute(
                "SELECT * FROM decisions WHERE session_id = ? ORDER BY created_at DESC LIMIT ?",
                (session_id, limit),
            ).fetchall()
        return [_row_dict(row) or {} for row in rows]

    def save_overlay_push(
        self,
        *,
        session_id: str,
        session_key: str,
        decision_id: str | None,
        payload: dict[str, Any],
        expires_at: str | None,
    ) -> dict[str, Any]:
        """Persist a push for live delivery and later replay."""

        from uuid import uuid4

        push_id = f"push_{uuid4().hex}"
        created_at = _utc_now().isoformat()
        stored_payload = dict(payload)
        with self._write():
            # Use a dedicated monotonic counter, not COUNT(*).  Historical push
            # cleanup must never make a later push reuse an older sequence.
            self._connection.execute(
                """
                INSERT INTO session_push_counters (session_id, value)
                VALUES (?, 1)
                ON CONFLICT(session_id) DO UPDATE
                SET value = session_push_counters.value + 1
                """,
                (session_id,),
            )
            counter_row = self._connection.execute(
                "SELECT value FROM session_push_counters WHERE session_id = ?", (session_id,)
            ).fetchone()
            sequence = int(counter_row["value"]) if counter_row else 1
            # The database owns the canonical identity and per-session sequence.
            # Client-supplied fixture fields must never shadow them, otherwise an
            # old test push can suppress newer real pushes during WebSocket replay.
            stored_payload["push_id"] = push_id
            stored_payload["session_id"] = session_id
            stored_payload["session_key"] = session_key
            stored_payload["decision_id"] = decision_id
            stored_payload["sequence"] = sequence
            # A single global rowid cursor gives reconnecting clients a gap-free
            # replay order across sessions, independent of per-session sequences.
            cursor = int(
                self._connection.execute(
                    "SELECT COALESCE(MAX(rowid), 0) + 1 FROM overlay_pushes"
                ).fetchone()[0]
            )
            stored_payload["cursor"] = cursor
            payload = stored_payload
            self._connection.execute(
                """
                INSERT INTO overlay_pushes (
                    rowid, push_id, session_id, session_key, decision_id, sequence, payload, expires_at, created_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    cursor,
                    push_id,
                    session_id,
                    session_key,
                    decision_id,
                    sequence,
                    json.dumps(payload, ensure_ascii=False),
                    expires_at,
                    created_at,
                ),
            )
        return {
            "push_id": push_id,
            "session_id": session_id,
            "session_key": session_key,
            "decision_id": decision_id,
            "sequence": sequence,
            "cursor": cursor,
            "payload": payload,
            "expires_at": expires_at,
            "created_at": created_at,
            "acknowledged_at": None,
        }

    def list_overlay_pushes(
        self, session_key: str | None = None, after_sequence: int = 0, limit: int = 100
    ) -> list[dict[str, Any]]:
        query = "SELECT rowid, * FROM overlay_pushes WHERE sequence > ?"
        params: list[Any] = [after_sequence]
        if session_key:
            query += " AND session_key = ?"
            params.append(session_key)
        if session_key:
            # Session sequences are monotonic within that session.
            query += " ORDER BY sequence LIMIT ?"
        else:
            # Wildcard replay crosses sessions whose sequences are independent;
            # global sequence ordering would bury a fresh push beneath an old
            # session with a larger revision.  Creation time is the stable
            # replay order for monitoring connections.
            query += " ORDER BY created_at, sequence LIMIT ?"
        params.append(limit)
        with self._lock:
            rows = self._connection.execute(query, params).fetchall()
        # Repair legacy rows whose embedded fixture sequence differs from the
        # canonical database sequence (for example an old test push with
        # payload.sequence=999 but database.sequence=1).
        return self._attach_cursor(rows)

    def _attach_cursor(self, rows: list[sqlite3.Row]) -> list[dict[str, Any]]:
        items: list[dict[str, Any]] = []
        for row in rows:
            item = _row_dict(row) or {}
            if isinstance(item.get("payload"), str):
                item["payload"] = json.loads(item["payload"])
            payload = item.get("payload")
            if isinstance(payload, dict):
                payload["push_id"] = item.get("push_id")
                payload["session_id"] = item.get("session_id")
                payload["session_key"] = item.get("session_key")
                payload["decision_id"] = item.get("decision_id")
                payload["sequence"] = item.get("sequence")
                payload["cursor"] = item.get("rowid")
            items.append(item)
        return items

    def max_push_cursor(self) -> int:
        """Return the newest global overlay push cursor, or 0 when empty."""

        with self._lock:
            row = self._connection.execute(
                "SELECT COALESCE(MAX(rowid), 0) FROM overlay_pushes"
            ).fetchone()
        return int(row[0]) if row else 0

    def list_overlay_pushes_after_cursor(self, cursor: int, limit: int = 200) -> list[dict[str, Any]]:
        """Replay pushes after a global cursor in gap-free creation order."""

        with self._lock:
            rows = self._connection.execute(
                "SELECT rowid, * FROM overlay_pushes WHERE rowid > ? ORDER BY rowid ASC LIMIT ?",
                (cursor, limit),
            ).fetchall()
        return self._attach_cursor(rows)

    def list_latest_overlay_pushes(self, session_key: str, limit: int = 5) -> list[dict[str, Any]]:
        """Return the newest pushes for one session, oldest first, for idempotent sync."""

        with self._lock:
            rows = self._connection.execute(
                "SELECT rowid, * FROM overlay_pushes WHERE session_key = ? "
                "ORDER BY rowid DESC LIMIT ?",
                (session_key, limit),
            ).fetchall()
        return list(reversed(self._attach_cursor(rows)))

    def acknowledge_overlay_push(self, push_id: str, action: str | None = None) -> bool:
        with self._write():
            cursor = self._connection.execute(
                "UPDATE overlay_pushes SET acknowledged_at = ? WHERE push_id = ? AND acknowledged_at IS NULL",
                (_utc_now().isoformat(), push_id),
            )
            if action:
                from uuid import uuid4

                self._connection.execute(
                    """
                    INSERT INTO overlay_actions (action_id, push_id, action, payload, created_at)
                    VALUES (?, ?, ?, '{}', ?)
                    """,
                    (f"act_{uuid4().hex}", push_id, action, _utc_now().isoformat()),
                )
        return cursor.rowcount == 1

    def update_conversation(self, event: PlatformEvent) -> tuple[int, str]:
        """Update legacy conversation state and return revision and association status."""

        with self._lock:
            platform = event.platform or ""
            shop_id = event.shop_id or ""
            account_id = event.operator_account or ""
            row = self._connection.execute(
                """
                SELECT revision, payload FROM conversations
                WHERE platform = ? AND shop_id = ? AND account_id = ? AND conversation_id = ?
                """,
                (platform, shop_id, account_id, event.conversation_id),
            ).fetchone()
            legacy_row = None
            if row is None:
                legacy_row = self._connection.execute(
                    """
                    SELECT revision, payload FROM conversations
                    WHERE platform = '' AND shop_id = '' AND account_id = '' AND conversation_id = ?
                    """,
                    (event.conversation_id,),
                ).fetchone()
                row = legacy_row
            previous = json.loads(row["payload"]) if row else {}
            revision = int(row["revision"]) + 1 if row else 1
            order_ids = _merge_ids(previous.get("order_ids"), event.order_ids)
            order_item_ids = _merge_ids(previous.get("order_item_ids"), event.order_item_ids)
            product_ids = _merge_ids(previous.get("product_ids"), event.product_ids)
            association_status = "confirmed" if len(order_ids) == 1 else "ambiguous" if order_ids else "missing"
            fact = event.payload.get("fact") if isinstance(event.payload, dict) else None
            previous_facts = previous.get("facts")
            facts = dict(previous_facts) if isinstance(previous_facts, dict) else {}
            previous_by_order = previous.get("facts_by_order")
            facts_by_order: dict[str, dict[str, Any]] = {}
            if isinstance(previous_by_order, dict):
                for order_id_key, entry in previous_by_order.items():
                    if isinstance(order_id_key, str) and isinstance(entry, dict):
                        facts_by_order[order_id_key] = dict(entry)
            previous_timestamps = previous.get("fact_timestamps")
            fact_timestamps: dict[str, str] = {}
            if isinstance(previous_timestamps, dict):
                for key, value in previous_timestamps.items():
                    if isinstance(key, str) and isinstance(value, str) and value:
                        fact_timestamps[key] = value
            fact_kind = fact.get("kind") if isinstance(fact, dict) else None
            if isinstance(fact_kind, str) and fact_kind in {"order", "logistics"} and isinstance(fact, dict):
                occurred = event.occurred_at
                if occurred.tzinfo is None:
                    occurred = occurred.replace(tzinfo=UTC)
                incoming_ts = occurred.astimezone(UTC).isoformat()
                fact_order_id = str(fact.get("order_id") or "") or "_"
                order_key = f"{fact_kind}:{fact_order_id}"
                if incoming_ts >= fact_timestamps.get(order_key, ""):
                    facts_by_order.setdefault(fact_order_id, {})[fact_kind] = fact
                    fact_timestamps[order_key] = incoming_ts
                    if incoming_ts >= fact_timestamps.get(fact_kind, ""):
                        facts[fact_kind] = fact
                        fact_timestamps[fact_kind] = incoming_ts
            is_message_event = event.event_type == "message"
            attachments = (
                [item.model_dump() for item in event.attachments]
                if is_message_event
                else previous.get("attachments", [])
            )
            last_message = (
                event.message_text or ""
                if is_message_event
                else previous.get("last_message", "")
            )
            previous_profile = previous.get("customer_profile")
            incoming_profile = event.payload.get("customer_profile") if isinstance(event.payload, dict) else None
            customer_profile = dict(previous_profile) if isinstance(previous_profile, dict) else {}
            if isinstance(incoming_profile, dict):
                customer_profile.update(incoming_profile)
            state = {
                **previous,
                "conversation_id": event.conversation_id,
                "platform": event.platform,
                "shop_id": event.shop_id,
                "collector_id": event.collector_id or previous.get("collector_id"),
                "operator_account": event.operator_account or previous.get("operator_account"),
                "buyer_id": event.buyer_id or previous.get("buyer_id"),
                "customer_profile": customer_profile,
                "order_ids": order_ids,
                "order_item_ids": order_item_ids,
                "product_ids": product_ids,
                "facts": facts,
                "facts_by_order": facts_by_order,
                "fact_timestamps": fact_timestamps,
                "last_message": last_message,
                "attachments": attachments,
                "association_status": association_status,
                "context_revision": revision,
                "updated_at": _utc_now().isoformat(),
            }
            with self._write():
                if legacy_row is not None:
                    self._connection.execute(
                        """
                        DELETE FROM conversations
                        WHERE platform = '' AND shop_id = '' AND account_id = '' AND conversation_id = ?
                        """,
                        (event.conversation_id,),
                    )
                self._connection.execute(
                    """
                    INSERT OR REPLACE INTO conversations
                        (platform, shop_id, account_id, conversation_id, revision, payload)
                    VALUES (?, ?, ?, ?, ?, ?)
                    """,
                    (
                        platform,
                        shop_id,
                        account_id,
                        event.conversation_id,
                        revision,
                        json.dumps(state, ensure_ascii=False),
                    ),
                )
        return revision, association_status

    def get_conversation(
        self,
        conversation_id: str,
        *,
        platform: str | None = None,
        shop_id: str | None = None,
        account_id: str | None = None,
    ) -> dict[str, Any] | None:
        with self._lock:
            if platform and shop_id:
                if account_id is not None:
                    row = self._connection.execute(
                        """
                        SELECT payload FROM conversations
                        WHERE platform = ? AND shop_id = ? AND account_id = ? AND conversation_id = ?
                        """,
                        (platform, shop_id, account_id, conversation_id),
                    ).fetchone()
                    if row:
                        return json.loads(row["payload"])
                rows = self._connection.execute(
                    """
                    SELECT payload FROM conversations
                    WHERE platform = ? AND shop_id = ? AND conversation_id = ?
                    ORDER BY revision DESC LIMIT 2
                    """,
                    (platform, shop_id, conversation_id),
                ).fetchall()
                if len(rows) == 1:
                    return json.loads(rows[0]["payload"])
                legacy = self._connection.execute(
                    """
                    SELECT payload FROM conversations
                    WHERE platform = '' AND shop_id = '' AND account_id = '' AND conversation_id = ?
                    """,
                    (conversation_id,),
                ).fetchone()
                return json.loads(legacy["payload"]) if legacy else None
            row = self._connection.execute(
                """
                SELECT payload FROM conversations
                WHERE conversation_id = ?
                ORDER BY revision DESC LIMIT 1
                """,
                (conversation_id,),
            ).fetchone()
        return json.loads(row["payload"]) if row else None

    def add_focus_history_entries(self, entries: list[dict[str, Any]]) -> int:
        """Persist a batch of interaction-layer focus observations for audit."""

        from uuid import uuid4

        created_at = _utc_now().isoformat()
        with self._write():
            for entry in entries:
                self._connection.execute(
                    """
                    INSERT INTO focus_history
                        (entry_id, agent_id, session_key, state, detail, occurred_at, created_at)
                    VALUES (?, ?, ?, ?, ?, ?, ?)
                    """,
                    (
                        f"fh_{uuid4().hex}",
                        entry.get("agent_id"),
                        entry.get("session_key"),
                        str(entry.get("state") or "unknown"),
                        entry.get("detail"),
                        str(entry.get("occurred_at") or created_at),
                        created_at,
                    ),
                )
        return len(entries)

    def list_event_sequences_for_reconciliation(
        self, *, producer_instance: str | None = None, limit: int = 5000
    ) -> list[dict[str, Any]]:
        """Return ordered collector sequence markers for continuity auditing."""

        sql = """
            SELECT producer_instance, sequence, event_id, trace_id, session_key
            FROM platform_events
            WHERE message_type = 'platform.message.created' AND sequence IS NOT NULL
        """
        params: list[Any] = []
        if producer_instance:
            sql += " AND producer_instance = ?"
            params.append(producer_instance)
        sql += " ORDER BY producer_instance, rowid LIMIT ?"
        params.append(limit)
        with self._lock:
            rows = self._connection.execute(sql, params).fetchall()
        return [_row_dict(row) or {} for row in rows]

    def list_focus_history(self, limit: int = 100) -> list[dict[str, Any]]:
        """Return the most recent focus observations in chronological order."""

        with self._lock:
            rows = self._connection.execute(
                "SELECT * FROM focus_history ORDER BY occurred_at DESC, created_at DESC LIMIT ?",
                (limit,),
            ).fetchall()
        return [_row_dict(row) or {} for row in reversed(rows)]
