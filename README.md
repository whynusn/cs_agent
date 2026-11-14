# CS Agent

Windows-first customer service decision assistant.

The active Qianniu ingestion path is the **read-memory collector**. The collector runs beside the Qianniu PC client, reads decrypted message blocks from process memory, and posts normalized events to this service. Browser workbench capture, direct IM WebSocket, ACCS H5, and official TOP API adapters were removed from the codebase because they were not reliable paths for current buyer messages.

## Core flow

```text
Qianniu PC client
  → read-memory collector
  → POST /v1/platform/events
  → idempotent SQLite event store
  → conversation snapshot
  → knowledge retrieval / decision service
```

The service keeps these capabilities:

- Excel knowledge-source import with source row preservation;
- deterministic source and semantic keys;
- persisted draft knowledge units in SQLite;
- platform-neutral event ingestion with `event_id` idempotency;
- local lexical retrieval;
- decision-context assembly with `report` / `present` operator signals;
- OpenAI-compatible/Ollama endpoint management with local fallback;
- staged decision streaming over SSE;
- Bun/Vite management console served directly by FastAPI.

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
    "payload": {"source": "qianniu_memory_collector", "mid": "4404863193134"}
  }'
```

Required top-level fields are `event_id`, `platform`, `shop_id`, `conversation_id`, `event_type`, and `occurred_at`. `event_id` is the idempotency key. The collector should derive it from the stable Qianniu message ID (`mid`), for example `qn-<mid>`.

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
