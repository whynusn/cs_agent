# CS Agent

Windows-first customer service decision assistant.

The first vertical slice provides:

- Excel knowledge-source import with source row preservation;
- deterministic source and semantic keys so repeat imports do not create duplicate knowledge entries;
- persisted draft knowledge units in SQLite;
- platform-neutral event ingestion;
- local lexical retrieval;
- decision-context assembly with `report`/`present` operator signals;
- natural-language knowledge change proposals with conversational confirmation.
- optional OpenAI-compatible/Ollama endpoint management with local fallback;
- staged decision streaming over SSE, including retrieval stages and model text deltas;
- a Pinduoduo browser-authenticated message listener that normalizes events and triggers decisions;
- a Bun/Vite management console served directly by FastAPI.

Connector contracts are defined for platform events and external fact providers. No platform credentials are required for the first vertical slice.

## Run

```bash
uv sync
uv run uvicorn cs_agent.main:app --reload
```

The default database is `data/cs_agent.sqlite3`. Set `CS_AGENT_DB_PATH` to use another path.

Logs are written as redacted JSONL to `data/logs/cs-agent.jsonl` with rotating backups. Each request has an `X-Request-ID`; platform events and login sessions also include their stable IDs. Customer message bodies, cookies, authorization headers, and phone numbers are not written to logs.

## First requests

```bash
curl http://127.0.0.1:8000/health
curl -F file=@reference/样例知识源/家具电商售后AI客服规则表.xlsx \
  http://127.0.0.1:8000/v1/knowledge/import/xlsx
```

## Manual platform login

Install the browser runtime once:

```bash
uv run playwright install chromium
```

Start the API and open a persistent login browser for a platform:

```bash
uv run uvicorn cs_agent.main:app --host 127.0.0.1 --port 8765
curl -X POST http://127.0.0.1:8765/v1/connectors/pdd/login/start
```

Use `qianniu` instead of `pdd` for the Taobao/Qianniu login page. The response contains a `login_id`; log in manually in the opened browser, then query:

```bash
curl http://127.0.0.1:8765/v1/connectors/qianniu/login/<login_id>
tail -f data/logs/cs-agent.jsonl
```

The management console exposes this as **浏览器工作台登录**, alongside the
official **OAuth/API** option. The browser option does not require AppKey,
AppSecret, or OAuth; it opens a visible persistent Qianniu workbench and keeps
the local browser profile. For `browser`, `auto`, and `direct_ws` transports,
the service starts the listener automatically as soon as the browser URL looks
authenticated; the button in the console is only an immediate retry control.
The equivalent API call is:

```bash
curl -X POST \
  'http://127.0.0.1:8765/v1/connectors/qianniu/login/start?transport=browser'
```

The console also exposes **实验直连 WebSocket**. This mode reuses the browser
profile only to obtain the Taobao IM session, then connects directly to the
Qianniu IM WebSocket and decodes JSON or Base64/MessagePack sync frames; it does
not depend on a visible message-center DOM. Start it with:

```bash
curl -X POST \
  'http://127.0.0.1:8765/v1/connectors/qianniu/login/start?transport=direct_ws'
```

This is an experimental, read-only adapter. The browser must have a valid Taobao
IM login session; reaching `work.taobao.com` alone is not proof of that state.
If the H5 token endpoint reports an expired session or the profile lacks the
required IM cookie, the console reports that reason, keeps retrying with a
bounded backoff, and emits no message events until the login state is valid.
The adapter does not print or persist cookies, tokens, or raw message frames.

The console distinguishes “等待千牛登录态” from “消息监听中”. After login,
the service obtains the IM token, registers the direct WebSocket, acknowledges
incoming frames, sends heartbeats, decodes JSON or Base64/MessagePack sync
payloads, and normalizes buyer messages into the common event pipeline. The
browser DOM is not required for the direct WebSocket transport. Sending buyer
messages and official order/fact APIs remain separate capabilities and are not
enabled by this listener. Close the browser session while retaining its local
profile with:

```bash
curl -X POST http://127.0.0.1:8765/v1/connectors/qianniu/login/<login_id>/close
```

The normalized event contract remains the boundary for future logistics, cost, and other fact adapters.

For the Qianniu browser adapter, set `CS_AGENT_QIANNIU_SHOP_ID` when the
platform payload does not include a shop identifier. `CS_AGENT_TENANT_ID`
controls the tenant value passed to the connector runtime. The browser adapter
is currently read-only: it observes incoming workbench traffic and does not
send replies or query official order APIs.

To use the official TOP path, configure `CS_AGENT_QIANNIU_APP_KEY`,
`CS_AGENT_QIANNIU_APP_SECRET`, and `CS_AGENT_QIANNIU_REDIRECT_URI`, then open
`/v1/connectors/qianniu/oauth/authorize`. The callback stores the local
authorized session without returning it to the browser. The console then lets
you start an API-only session. `CS_AGENT_QIANNIU_TRANSPORT=api` can be used to
require the official API path for explicitly automatic sessions; the console's
browser button always remains a browser-only choice. `CS_AGENT_QIANNIU_TOPIC`
controls the official message topic and `CS_AGENT_QIANNIU_POLL_INTERVAL`
controls polling frequency.

When using the Vite development frontend, set
`CS_AGENT_QIANNIU_OAUTH_RETURN_URL=http://127.0.0.1:4173/`; the default return
URL targets the built frontend served by FastAPI on port `8765`.

After authorization, start an API-only session with:

```bash
curl -X POST http://127.0.0.1:8765/v1/connectors/qianniu/openapi/connect
```

The official path currently reads Qianniu message-center/offline messages and
queries buyer orders. The documented `taobao.jindoucloud.message.send` endpoint
is deliberately disabled because the official documentation marks it as an
internal debugging interface; it is not treated as a buyer Wangwang reply API.

## Management console

The management console is a dependency-light vanilla TypeScript app built with Bun and Vite. During development, run:

```bash
cd frontend
bun install
bun run dev
```

Open `http://127.0.0.1:4173`. The Vite dev server proxies `/health` and `/v1` to the FastAPI service on port `8765`.

For a single-server deployment, build it once and let FastAPI serve `frontend/dist`:

```bash
cd frontend
bun run build
cd ..
uv run uvicorn cs_agent.main:app --host 127.0.0.1 --port 8765
```

Then open `http://127.0.0.1:8765/`.

The console's “模型设置” page stores endpoint configuration in SQLite. When enabled, local retrieval and risk checks run first; the model only drafts a response from those evidence units. Endpoint failures fall back to the local draft and surface a human-readable notice.
