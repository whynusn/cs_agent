# CS Agent native local stack

This is the native Plan A implementation: two small processes, no Python runtime, no
local model, and no vector database.

- `csagent-collector.exe` — native Windows Qianniu collector. It discovers the operator
  identity, combines UIA/filesystem/UDP activity triggers with bounded private-memory
  scanning and periodic full recovery, keeps a persistent bounded outbox, posts canonical
  events one-by-one, and reports heartbeat metrics.
- `csagent-agent.exe` — native backend and dark, draggable overlay card. It owns SQLite sessions, idempotent
  event ingestion, focus resolution, overlay pushes, and a small Win32 overlay window.

## HTTP API

- `GET /healthz`
- `POST /v1/platform/events/batch` — header `X-Collector-Token`
- `POST /v1/platform/collectors/heartbeat` — header `X-Collector-Token`; registers a live collector
- `GET /v1/platform/collectors` — current heartbeat registry snapshot
- `GET /v1/sessions`
- `GET /v1/sessions/{session_id}/messages`
- `POST /v1/sessions/focus/resolve`
- `GET /v1/overlay/focus` — current UIA focus session and diagnostic status
- `GET /v1/overlay/focus/history` — bounded recent focus-pipeline trace
- `GET /v1/overlay/pushes?since=0&token=...`

SQLite runs in WAL mode with a 4 MiB page cache and memory-mapping disabled to keep RSS
low. The release profile uses size optimization, LTO, one codegen unit, and symbol
stripping.

## UIA session focus

`csagent-agent.exe` contains a bounded UIA focus companion. It selects the largest
`AliWorkbench`/`Qianniu` top-level window, polls its UIA subtree at
`CS_AGENT_FOCUS_POLL_INTERVAL_MS` (default and packaged-launcher value: 250 ms),
and reads the currently selected `SelectionItem` row. Conversation/buyer markers are
resolved through the match-only `/v1/sessions/focus/resolve` API.

Focus only changes overlay presentation. Until a session is matched, the overlay stays
empty; new pushes from other sessions do not appear. After a focus switch, the overlay is
reset and then reads only pushes/customer messages for the focused `session_key`.

Qianniu's current UIA tree does not expose its CEF conversation list reliably. The agent
therefore watches Qianniu's local `app.log` conversation-change events
(`SetActiveCid`, `im.uiutil.onConversationChange`) as an exact native focus source. The
native watcher uses async `ReadDirectoryChangesW` with an `OVERLAPPED` event and filters
the notification to `app.log`; `FindFirstChangeNotificationW` remains available as a
fallback with `CS_AGENT_FOCUS_WATCH_MODE=auto|rdcw|find-first`. Filesystem events wake it
immediately; a 1-second timeout is only a liveness fallback. Complete log lines and a
complete marker in the still-unflushed tail are processed immediately, and the watcher
uses a 64 KiB directory-change buffer. If repeated directory notifications are
unavailable on a machine, the watcher falls back to `FindFirstChangeNotificationW`
and a bounded app.log tail liveness check at `CS_AGENT_FOCUS_LOG_POLL_INTERVAL_MS`;
the tail reader exits immediately when the file length is unchanged. The overlay is
also posted an immediate refresh
message when focus changes. There is no periodic overlay poll: a one-shot Win32 timer
only handles temporary copy-feedback expiry.

Focus triggers are coordinated by one orchestrator. Filesystem, UIA, memory
hot-region and timer triggers enter a single channel; file offsets and the pending log
tail are owned exclusively by the orchestrator's `LogReader`, so multiple triggers can
request a log check without double-reading or losing bytes. The dispatcher routes a
trigger to the cheapest suitable probe rather than broadcasting every trigger to every
source: file events read `app.log`, UIA events invoke the UIA/memory assist routes, and
timers are only liveness/fallback.

While native log focus is healthy, an optional UIA event/assist path is controlled by
`CS_AGENT_FOCUS_UIA_ASSIST_INTERVAL_MS` (`0` disables it; packaged-launcher value:
`250`). When enabled, a dedicated STA thread subscribes to `ElementSelected`,
`SelectionItem.IsSelected`, structure-changed, and focus-changed events, then triggers a
bounded selected-row scan. It is only an early hint: it never clears focus, and native
log events still override it afterward. A memory hot-region probe is available
behind `CS_AGENT_FOCUS_MEMORY_ASSIST` (default `0`): a background thread polls
Qianniu's pending log buffers via `ReadProcessMemory`, where a freshly composed
`SetActiveCid` line becomes visible ~70–120 ms after a real conversation switch —
before the `app.log` flush (134–191 ms during the switch burst, seconds when idle).
The poll cadence follows `CS_AGENT_FOCUS_MEMORY_POLL_MS` (default `100`), candidate
regions are rediscovered every 30 s, and traces carry only the conversation id and
log uptime — never the surrounding buffer bytes.

On the tested Qianniu/CEF build, the UIA tree exposes only top-level Qt/CEF windows and a
legacy render window; it does not expose conversation rows or `SelectionItemPattern`.
Therefore UIA selection events are not a reliable focus source here. Live timing showed
UIA callbacks can precede `app.log` by roughly 300–500 ms, but the current bounded UIA
scan did not complete before the native log resolution. The setting is useful for
diagnosing future Qianniu builds and for driving the reserved memory probe.
The native event source has higher priority than generic UIA selection, still resolves
through the same match-only store API, and still cannot create a session. If neither
source can resolve the selected conversation, the overlay remains in
“等待千牛会话/未匹配” rather than falling back to the globally newest push.

Recent focus-pipeline events are available for latency diagnosis at
`GET /v1/overlay/focus/history`.

Detailed focus-switch logging is off by default. Set
`CS_AGENT_FOCUS_VERBOSE_LOG=1` before startup, or toggle it at runtime with
`POST /v1/overlay/focus/verbose-log?enabled=1&token=...`, to print every focus
observation/switch to stderr. When enabled it also appends the same records to
`focus-verbose.log` beside the SQLite database unless
`CS_AGENT_FOCUS_VERBOSE_LOG_PATH` is set. Switch records include `source`
(`native-log` or `uia`), `trigger` (`file-event` or `timer-poll`), the previous and
current `session_key`, and the resulting status. The same records remain available in
the bounded focus history endpoint.

## Agent → server relay (T4/T5/T7)

With `CS_AGENT_RELAY_URL` set, `csagent-agent.exe` also runs three relay threads toward
the decision server. Unset (the packaged default) keeps the deployment local-only.

- **T4 uplink** (`relay/uplink.rs`) — every batch accepted into the local store is first
  written to the crash-safe relay outbox, then POSTed to `/v1/platform/events/batch` with
  the same `X-Collector-Token/-Id/-Shop-Id` headers. 2xx deletes the spool file, 4xx
  dead-letters it, 5xx/network errors retry with exponential backoff (capped at 30 s).
- **T5 drafts WebSocket** (`relay/drafts_ws.rs`) — a synchronous `tungstenite` client
  connects to `/v1/overlay/ws?token=...&last_sequence=<local max>`, sends `cache_state`
  for every known session, replays missed pushes, caches each decision push into SQLite,
  refreshes the overlay immediately when the push belongs to the focused session, and
  answers with `ack`/`action` frames. Disconnections reconnect with backoff; `ping`
  frames keep the link alive.
- **T7 focus report** (`relay/focus_report.rs`) — the audit trail's focus trace is
  drained and batch-POSTed to `/v1/agent/focus-history` every
  `CS_AGENT_FOCUS_REPORT_INTERVAL_MS` milliseconds (default 5000).

Relay environment variables:

| Variable | Default | Purpose |
| --- | --- | --- |
| `CS_AGENT_RELAY_URL` | unset | Decision-server base URL; unset disables the relay |
| `CS_AGENT_RELAY_OUTBOX_DIR` | `<data dir>/relay-outbox` | Crash-safe T4 spool directory |
| `CS_AGENT_RELAY_WS_ENABLED` | `true` | Enable the T5 drafts WebSocket client |
| `CS_AGENT_FOCUS_REPORT_INTERVAL_MS` | `5000` | T7 upload interval (1000–300000) |

Relay logs contain counts and status codes only — never payloads or tokens.

## Run on Windows

1. Copy the packaged directory to the customer-service machine.
2. Start both processes by double-clicking `run-all.vbs`; this avoids leaving an empty
   console window. Use `run-all.cmd` only for console diagnostics.
3. Stop them with `stop-all.cmd`.

The collector scans `Qianniu.exe`/`AliWorkbench.exe` by default. Its first full scan
covers every committed private region of at least 64 KiB (real Qianniu chat records
live in sub-megabyte heap regions) and keeps up to six hot windows around the
regions that produced events; later scans read only those windows and skip
unchanged pages, with a periodic full recovery scan. Activity from UIA, optional
filesystem patterns, and optional UDP datagrams wakes the scanner immediately.

## Collector installation and configuration

For a standalone collector, copy the package and run `install-collector.cmd`. It copies
`csagent-collector.exe` to `%LOCALAPPDATA%\CsAgent\native-collector`, writes
`collector.ini`, creates a one-minute interactive scheduled task named
`CS Agent Qianniu Collector`, and starts it immediately. Run `uninstall-collector.cmd`
to stop and remove the task.

The collector accepts `-c collector.ini` or `--config collector.ini`; without an argument
it looks beside the executable, then in `%LOCALAPPDATA%\CsAgent\collector.ini`, then in
the current directory. `CS_AGENT_*` environment variables remain supported for compatibility.
A local named mutex based on `collector.id` prevents a second instance from collecting.

Delivery uses `/v1/platform/events/batch` and `/v1/platform/collectors/heartbeat`, with
`X-Collector-Id`, `X-Shop-Id`, and `X-Collector-Token`. Events are posted one at a time so
one malformed event cannot poison a batch. Successful delivery deletes the corresponding
outbox file; failed delivery retries after `server.retry_delay_ms`. The persistent outbox
keeps canonical events oldest-first and moves the oldest files to `outbox/overflow` when
`max_files` or `max_bytes` is exceeded. Logs contain event IDs and counters, not message
text, and rotate at 10 MiB.

The backend listens on `127.0.0.1:8765` in the development scripts. Both processes use the
local development token `local-dev-token`; change it before real deployment.

## Build from Linux

```bash
cd native
./scripts/build-windows.sh
```

The script runs formatting, tests, clippy, then uses `cargo xwin` to build the
`x86_64-pc-windows-msvc` release binaries and packages them under `dist/`.

To copy the package to the local Windows VM:

```bash
./scripts/deploy-windows.sh
```

Default deployment target is `wangyu@127.0.0.1:2222:C:/Users/wangyu/Desktop/cs-agent-native-1.0.0-win-x64`.
Override with `WIN_HOST`, `WIN_PORT`, `WIN_USER`, or `WIN_TARGET_DIR`.
