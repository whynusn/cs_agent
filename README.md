# CS Agent

Windows-first customer service decision assistant.

The active Qianniu ingestion path is the **local message collector**. The collector runs beside the Qianniu PC client, collects locally available buyer message events, and posts normalized events to this service. Browser workbench capture, direct IM WebSocket, ACCS H5, and official TOP API adapters were removed from the codebase because they were not reliable paths for current buyer messages.

## Core flow

```text
Qianniu PC client
  → local message collector
  → POST /v1/platform/events/batch
  → idempotent SQLite event store + canonical session resolution
  → session message timeline
  → decision scheduler (quiet window / max wait / stale-revision guard)
  → SQLite decision + Overlay push / console
```

The service keeps these capabilities:

- v1 standard event envelope, per-event batch acknowledgement, duplicates, and rejections;
- canonical `platform + shop_id + account_id + conversation_id` sessions with `session_key` and UUIDv7 internal IDs;
- provisional/ambiguous session handling and idempotent message storage;
- event processing state, dead-letter isolation, and replay;
- Excel knowledge-source import with source row preservation and proposal/approval workflow;
- approved-knowledge-only lexical retrieval;
- deterministic decision assembly with `report` / `present` operator signals;
- quiet-window decision batching and overlay push fan-out;
- multi-endpoint OpenAI-compatible/Ollama routing with priority, circuit breaker, fallback, and call audit;
- staged decision streaming over SSE;
- Vite management console served directly by FastAPI;
- Windows Overlay Companion for copy/confirm/dismiss/report actions.

## Run

```bash
uv sync
uv run uvicorn cs_agent.main:app --reload
```

The default database is `data/cs_agent.sqlite3`. Set `CS_AGENT_DB_PATH` to use another path. Logs are redacted JSONL in `data/logs/cs-agent.jsonl`.

## Memory-collector event API

The collector posts to:

```bash
curl -X POST http://127.0.0.1:8765/v1/platform/events \
  -H 'Content-Type: application/json' \
  -d '{
    "event_id": "qn-4404863193134",
    "platform": "taobao",
    "shop_id": "2223047093745",
    "conversation_id": "2223047093745.1-2218407736478.1#11001@cntaobao",
    "event_type": "message",
    "occurred_at": "2026-11-14T20:58:01+08:00",
    "buyer_id": "2218407736478",
    "message_text": "qn-test-2026",
    "payload": {"source": "qianniu_local_collector", "mid": "4404863193134"}
  }'
```

Required top-level fields are `event_id`, `platform`, `shop_id`, `conversation_id`, `event_type`, and `occurred_at`. `event_id` is the idempotency key. The collector should derive it from the stable Qianniu message ID (`mid`), for example `qn-<mid>`.

## v1 standard event protocol

The preferred collector API is batched and acknowledges every event independently:

```bash
curl -X POST http://127.0.0.1:8765/v1/platform/events/batch \
  -H 'Content-Type: application/json' \
  -d '{"batch_id":"b-001","events":[{"schema_version":"1.0","event_id":"evt-1","message_type":"platform.message.created","producer":"qianniu-collector","producer_instance":"vm-01","occurred_at":"2026-11-15T00:40:00+08:00","sent_at":"2026-11-15T00:40:01+08:00","sequence":1,"idempotency_key":"qianniu|shop|agent|mid-1","payload":{"platform":"qianniu","shop_id":"shop","account_id":"agent","conversation_id":"conv-1","actor":{"type":"customer","id":"buyer"},"message":{"source_message_id":"mid-1","type":"text","text":"床架有划痕","attachments":[]},"source":{"capture":"uia","confidence":1.0}}}]}'
```

Response fields are `accepted`, `duplicates`, `rejected`, `retry_after_ms`, and `server_time`. JSON Schemas live in [schemas/v1](schemas/v1).

Canonical session resolution:

```bash
curl -X POST http://127.0.0.1:8765/v1/sessions/resolve \
  -H 'Content-Type: application/json' \
  -d '{"platform":"qianniu","shop_id":"shop","account_id":"agent","conversation_id":"conv-1"}'
```

`session_key` is `v1/<platform>/<base64url(shop_id)>/<base64url(account_id)>/<base64url(conversation_id)>`.

## Synthetic collector

When Qianniu login is unavailable, replay the checked-in standard-protocol fixture:

```bash
uv run python tools/event_simulator.py --server http://127.0.0.1:8765 --dry-run
uv run python tools/event_simulator.py --server http://127.0.0.1:8765
```

The fixture is [tests/fixtures/qianniu_events.jsonl](tests/fixtures/qianniu_events.jsonl).

## Manual decision request

```bash
curl http://127.0.0.1:8765/health

curl -X POST http://127.0.0.1:8765/v1/context/decision \
  -H 'Content-Type: application/json' \
  -d '{
    "platform": "taobao",
    "shop_id": "2223047093745",
    "conversation_id": "2223047093745.1-2218407736478.1#11001@cntaobao",
    "message": "家具有一点破损，怎么处理？",
    "order_ids": ["order-123"]
  }'
```

## Management console

Build the dependency-light vanilla TypeScript console:

```bash
cd frontend
bun install
bun run build
cd ..
uv run uvicorn cs_agent.main:app --host 127.0.0.1 --port 8765
```

Then open `http://127.0.0.1:8765/`.

For frontend development:

```bash
cd frontend
bun run dev
```

The Vite dev server proxies `/health` and `/v1` to FastAPI on port `8765`.

## Windows collector package

The Windows collector source and deployment scripts are in [collector/windows](collector/windows/README.md). It combines UIA triggers, bounded memory scanning, full-scan recovery, local outbox persistence, and idempotent POST delivery.

## Windows Overlay Companion

The overlay client is in [windows_overlay](windows_overlay/README.md). It polls or subscribes to `/v1/overlay/ws`, displays the reply draft and action steps, and records `copy`, `edit`, `confirm`, `dismiss`, or `report`. It never sends to Qianniu automatically.

Set `CS_AGENT_OVERLAY_TOKEN` on the backend and pass the same token to the overlay for authenticated local deployment.
