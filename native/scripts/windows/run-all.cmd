@echo off
setlocal
set CS_AGENT_HTTP_HOST=127.0.0.1
set CS_AGENT_HTTP_PORT=8765
set CS_AGENT_DATA_DIR=%LOCALAPPDATA%\CsAgent\native-agent
set CS_AGENT_DATABASE_PATH=%LOCALAPPDATA%\CsAgent\native-agent\csagent.sqlite3
set CS_AGENT_COLLECTOR_TOKEN=local-dev-token
set CS_AGENT_OVERLAY_TOKEN=local-overlay-token
set CS_AGENT_PLATFORM=taobao
set CS_AGENT_SHOP_ID=unknown-shop
set CS_AGENT_OPERATOR_ACCOUNT=tb940472610424
set CS_AGENT_FOCUS_PROCESS_NAMES=AliWorkbench,AliWorkbenchHelper,Qianniu
set CS_AGENT_FOCUS_POLL_INTERVAL_MS=250
set CS_AGENT_FOCUS_UIA_ASSIST_INTERVAL_MS=250
set CS_AGENT_FOCUS_MEMORY_ASSIST=0
set CS_AGENT_QIANNIU_LOG_PATH=C:\Users\Public\Documents\AliWorkbench\AliWorkbenchData\System\log\app.log
set CS_AGENT_FOCUS_LOG_POLL_INTERVAL_MS=250
if not defined CS_AGENT_FOCUS_VERBOSE_LOG set CS_AGENT_FOCUS_VERBOSE_LOG=0
set CS_AGENT_FOCUS_WATCH_MODE=auto

rem --- Agent -> decision-server relay (T4 uplink / T5 drafts WS / T7 focus report).
rem --- CS_AGENT_RELAY_URL must stay unset for a local-only deployment; set it to
rem --- the decision-server base URL to enable the relay trunks.
rem set CS_AGENT_RELAY_URL=http://127.0.0.1:8765
rem set CS_AGENT_RELAY_OUTBOX_DIR=%LOCALAPPDATA%\CsAgent\native-agent\relay-outbox
set CS_AGENT_RELAY_WS_ENABLED=1
set CS_AGENT_FOCUS_REPORT_INTERVAL_MS=5000

set CS_AGENT_SERVER_URL=http://127.0.0.1:8765
set CS_AGENT_COLLECTOR_TOKEN=local-dev-token
set CS_AGENT_COLLECTOR_ID=native-collector-1
set CS_AGENT_PRODUCER_INSTANCE=native-collector-1
set CS_AGENT_PLATFORM=taobao
set CS_AGENT_SHOP_ID=unknown-shop
set CS_AGENT_PROCESS_NAMES=AliWorkbench,Qianniu
set CS_AGENT_SCAN_INTERVAL_MS=1000
set CS_AGENT_FULL_SCAN_INTERVAL_MS=60000
set CS_AGENT_MAX_CHUNK_BYTES=1048576
set CS_AGENT_MAX_EVENTS_PER_SCAN=200
set CS_AGENT_OUTBOX_DIR=%LOCALAPPDATA%\CsAgent\native-collector-outbox

start "" "%~dp0csagent-agent.exe"
start "" "%~dp0csagent-collector.exe"
echo CS Agent native processes started.
