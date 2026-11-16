@echo off
setlocal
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

"%~dp0csagent-collector.exe"
