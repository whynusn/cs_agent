# Windows local collector

This directory contains a .NET Framework 4 console collector. It combines UIA activity triggers with bounded memory scanning and periodic full-scan recovery.

## Build

On the Windows host/VM:

```bat
cd collector\windows
build.bat
```

`build.bat` uses the installed .NET Framework 4 `csc.exe`; no SDK or Python is required.

On a Linux build machine with the .NET SDK, the same collector can be cross-compiled with:

```bash
cd collector/windows
dotnet publish QianniuCollector.csproj -c Release -o publish
```

The checked-in project uses `EnableWindowsTargeting=true`, targets `net48`, and produces `publish/QianniuCollector.exe`.

## Configure

Copy `collector.ini.example` to `collector.ini` beside `QianniuCollector.exe`, then set at least `shop_id`. If the service is configured with `CS_AGENT_COLLECTOR_TOKEN`, also set `server.token`.

Important settings:

- `memory.process_names`: Windows process names to discover, without `.exe`.
- `memory.signature_text`: lab signature; leave `QNLKMSG` for the synthetic target.
- `memory.json_parser_enabled`: enables native Qianniu MessagePack records plus a generic in-memory JSON-like parser for `mid`, `content`, and nearby fields.
- `uia.enabled`: subscribes to value/name/structure changes and wakes the scanner.
- `server.token`: sent as `X-Collector-Token`; set a strong random value in production.
- `outbox.max_pending_events`: in-memory pending-event cap; when reached, memory scanning pauses until the sender drains the queue.
- `outbox.max_files` / `outbox.max_bytes`: active outbox limits. When exceeded, the oldest pending file is moved to `logs/outbox/overflow`.

The collector also posts a heartbeat to `/v1/platform/collectors/heartbeat`. The heartbeat includes queue length, outbox files/bytes, pending limits, and cumulative scan/parse/delivery counters.

## Run

```bat
QianniuCollector.exe -c collector.ini
```

The collector takes a global named mutex based on `collector.id`, so a second instance exits immediately.

## Install as a scheduled task

```bat
cd collector\windows
install.bat
```

The installer builds/copies `QianniuCollector.exe`, writes `%LOCALAPPDATA%\CsAgent\collector\collector.ini`, and creates a one-minute `/it` scheduled task named `CS Agent Qianniu Collector`. The collector's local mutex prevents overlapping instances. `uninstall.bat` removes the task and stops the process.

## Server authentication and identity

Each POST includes:

- `X-Collector-Id`
- `X-Shop-Id`
- `X-Collector-Token` when `server.token` is configured

The server enables token validation with `CS_AGENT_COLLECTOR_TOKEN` and can restrict ids with `CS_AGENT_COLLECTOR_IDS`. Event bodies also carry `collector_id` and `operator_account`; heartbeats are posted to `/v1/platform/collectors/heartbeat`.

## Runtime behavior

- UIA value/name/structure changes wake the scanner; polling is the fallback.
- Memory scanning starts with a bounded hot window and periodically falls back to a full scan.
- `FileSystemWatcher` and UDP ports are optional triggers.
- A native MessagePack parser handles Qianniu chat records (`pushMsgType=bc_chat`), including conversation, sender/receiver, timestamp, and text content.
- A JSON-like fallback parser can extract `mid`, conversation, buyer/sender/receiver, content, and time fields from other in-memory payloads.
- Successful delivery removes the event from the local `logs/outbox` directory; failed events stay there and are reloaded after restart.
- Pending delivery is bounded by `outbox.max_pending_events`, `outbox.max_files`, and `outbox.max_bytes`; overflow files are moved to `logs/outbox/overflow` rather than silently growing without limit.
- The local log records event IDs and counters only, not message text. It rotates at 10 MB to `collector.log.1`.
- Collector process objects are released after each scan/UIA discovery cycle.
