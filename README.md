# CS Agent

Windows-first customer service decision assistant.

The active Qianniu ingestion path is the **local message collector**. The collector runs beside the Qianniu PC client, collects locally available buyer message events, and posts normalized events to this service. Browser workbench capture, direct IM WebSocket, ACCS H5, and official TOP API adapters were removed from the codebase because they were not reliable paths for current buyer messages.

The living full-system architecture page is [docs/architecture.html](docs/architecture.html).

## Core flow

```text
Qianniu PC client
  → csagent-collector.exe (UIA/file/UDP triggers + bounded memory scan)
  → POST events → csagent-agent.exe (local SQLite store + focus + native overlay)
  → T4 uplink: relay outbox → POST /v1/platform/events/batch
  → decision server (FastAPI + hybrid runtime): sessions, scheduler, decisions
  → T5 drafts: /v1/overlay/ws pushes → agent local cache → overlay card
  → T7 focus report: POST /v1/agent/focus-history (batched, async)
```

The service keeps these capabilities:

- v1 standard event envelope, per-event batch acknowledgement, duplicates, and rejections;
- canonical `platform + shop_id + account_id + conversation_id` sessions with `session_key` and UUIDv7 internal IDs;
- provisional/ambiguous session handling and idempotent message storage;
- event processing state, dead-letter isolation, and replay;
- Excel knowledge-source import with source row preservation and proposal/approval workflow;
- approved-knowledge-only lexical retrieval;
- Hybrid decision runtime (deterministic SOP state machine + controlled tools + LLM copy generation + output guardrails);
- recent conversation history injection into grounded model prompts;
- deterministic decision assembly with `report` / `present` operator signals;
- quiet-window decision batching and overlay push fan-out;
- interaction-layer recent-session recommendation cache with WebSocket sync and HTTP fallback;
- multi-endpoint OpenAI-compatible/Ollama routing with priority, circuit breaker, fallback, and call audit;
- staged decision streaming over SSE;
- Vite management console served directly by FastAPI;
- Windows Overlay Companion for copy/confirm/dismiss/report actions.

## Agent runtime

The product ships a single unified hybrid decision runtime (no runtime switch):

```text
load_context
  → negotiation_sop (deterministic compensation ladder & return-unlock state machine)
  → retrieve_knowledge (always-on global rules + contextual rules/templates by intent)
  → collect_tools (bounded native tool_calls or strict JSON-action fallback)
  → generate_copy (dedicated copywriting prompt, streaming, multi-variant)
  → output_guardrails (blacklist replacement, early-return lock, internal-leak filter)
```

It reads canonical session history with overflow-only rolling summaries, retrieves only
published knowledge scoped to shop/products, keeps `reference_only` SOP meta-docs out of
runtime prompts, and falls back to clean published customer templates (never internal
rules) when the model endpoint fails.

### Agent tools

The pipeline has a bounded controlled tool-collection stage. A tool receives a read-only
`ToolContext` (message, conversation, orders, products, attachments, retrieved
knowledge, uploaded image data URLs, and the SQLite store) and returns a
structured `ToolResult`. Tool output is injected into the grounded model prompt
and returned as `tool_results` in the decision response.

Register a Python tool before starting the backend:

```python
from cs_agent.decision.tools import FunctionTool, register_agent_tool

async def query_product_cost(context):
    return {
        "product_id": context.product_ids[0],
        "cost": 128.50,
        "currency": "CNY",
    }

register_agent_tool(FunctionTool(
    name="product_cost_query",
    description="查询商品成本，用于补偿方案测算",
    func=query_product_cost,
    should_run=lambda context: bool(context.product_ids),
))
```

For an external HTTP tool, use `HttpAgentTool` and provide an endpoint plus an
optional `should_run` predicate and `payload_builder`. Tool failures and
timeouts are isolated: the graph continues with a structured error result and
the prompt explicitly forbids inventing missing tool data.

Inspect the current registry and graph:

```bash
curl http://127.0.0.1:8765/v1/agent/tools
curl http://127.0.0.1:8765/v1/agent/graph
```

## Run

```bash
uv sync
uv run uvicorn cs_agent.main:app --reload
```

The default database is `data/cs_agent.sqlite3`. Set `CS_AGENT_DB_PATH` to use another path. Set `CS_AGENT_CONTEXT_MAX_CHARS` to cap the JSON context sent to the model (default `48000`; `0` disables trimming). Raw history is injected uncompressed up to `CS_AGENT_RAW_HISTORY_MAX_CHARS` (default `32000`) or `CS_AGENT_RAW_HISTORY_MAX_ITEMS` (default `600`); crossing either threshold compresses only the overflow prefix into a rolling summary rather than truncating it. Logs are redacted JSONL in `data/logs/cs-agent.jsonl`.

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
cd console
bun install
bun run build
cd ..
uv run uvicorn cs_agent.main:app --host 127.0.0.1 --port 8765
```

Then open `http://127.0.0.1:8765/`.

For console development:

```bash
cd console
bun run dev
```

The Vite dev server proxies `/health` and `/v1` to FastAPI on port `8765`.

## Windows collector package

The native collector is implemented in Rust and packaged from [native](native/README.md). It combines UIA, filesystem, and UDP activity triggers with bounded memory scanning, periodic full-scan recovery, a persistent bounded outbox, heartbeat metrics, and idempotent one-event-per-request POST delivery.

## Windows Native interaction

The primary Windows interaction path is now the native overlay embedded in `native/csagent-agent.exe`:

- Rust/Win32 topmost overlay card, with no WebView and no Python runtime;
- focus-bound presentation for the currently selected Qianniu session;
- reply draft display plus copy/dismiss/close actions;
- drag, topmost placement, DPI scaling, and copy feedback;
- no automatic sending to Qianniu.

The legacy `windows_shell/` and `windows_overlay/` WinForms implementations have been removed. See [native/README.md](native/README.md) for the native build and deployment details.

### Agent → server relay trunks (T4/T5/T7)

When `CS_AGENT_RELAY_URL` is set, `csagent-agent.exe` connects the customer machine to the decision server:

- **T4 event uplink** — accepted collector batches are spooled to a crash-safe relay outbox and POSTed to `/v1/platform/events/batch`; 2xx deletes, 4xx dead-letters, 5xx/network errors retry with backoff.
- **T5 drafts WebSocket** — the agent subscribes to `/v1/overlay/ws`, replays missed pushes via `cache_state`/`sync`, caches every decision push locally (focus switches read the cache instead of re-pushing), and reports overlay `ack`/`action` back to the server.
- **T7 focus history** — focus trace batches are uploaded to `POST /v1/agent/focus-history` every `CS_AGENT_FOCUS_REPORT_INTERVAL_MS` milliseconds.

Relay environment variables (set on the customer machine):

| Variable | Default | Purpose |
| --- | --- | --- |
| `CS_AGENT_RELAY_URL` | unset | Decision-server base URL; unset disables the relay entirely (local-only mode) |
| `CS_AGENT_RELAY_OUTBOX_DIR` | `<data dir>/relay-outbox` | Crash-safe spool directory for undelivered T4 batches |
| `CS_AGENT_RELAY_WS_ENABLED` | `true` | Subscribe to the T5 drafts WebSocket |
| `CS_AGENT_FOCUS_REPORT_INTERVAL_MS` | `5000` | T7 focus-history upload interval (1000–300000) |

Relay logs record only counts and status codes — never payloads or tokens.

The server-side focus history API:

```bash
curl -X POST http://127.0.0.1:8765/v1/agent/focus-history -H 'Content-Type: application/json' -d '{"events":[...]}'
curl http://127.0.0.1:8765/v1/agent/focus-history?limit=50
```

## Contract tests

`schemas/v1` is pinned from three directions so the JSON Schemas, the Python server validation, and the Rust serde types cannot drift apart:

- `tests/test_contract_schemas.py` — asserts `IngestionService.validate_standard` enforces every `platform_event` required field and that the server push/session/batch models match the schemas;
- `native/csagent-proto/tests/contract_schemas.rs` — `include_str!`s the same schemas and the shared fixture (`tests/fixtures/qianniu_events.jsonl`), deserializes every fixture line into the native protocol types, and pins the wire field names.
