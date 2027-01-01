@echo off
setlocal enabledelayedexpansion

set INSTALL_DIR=%LOCALAPPDATA%\CsAgent\native-collector
set CONFIG_FILE=%INSTALL_DIR%\collector.ini
set SOURCE_DIR=%~dp0

if not exist "%SOURCE_DIR%csagent-collector.exe" (
  echo csagent-collector.exe was not found beside install-collector.cmd.
  echo Run build-collector.cmd or copy it from the release package first.
  exit /b 1
)

if not exist "%INSTALL_DIR%" mkdir "%INSTALL_DIR%"
copy /y "%SOURCE_DIR%csagent-collector.exe" "%INSTALL_DIR%\csagent-collector.exe" >nul

echo CS Agent native collector installation
set SERVER_URL=http://127.0.0.1:8765
set SHOP_ID=
set OPERATOR=
set TOKEN=
set /p SERVER_URL=Server URL [%SERVER_URL%]:
set /p SHOP_ID=Shop ID [optional; blank lets server token decide]:
set /p OPERATOR=Operator account [%USERNAME%]:
set /p TOKEN=Collector token (optional):

if "%OPERATOR%"=="" set OPERATOR=%USERNAME%

(
  echo [server]
  echo url = %SERVER_URL%
  echo token = %TOKEN%
  echo timeout_ms = 8000
  echo heartbeat_interval_ms = 30000
  echo retry_delay_ms = 2000
  echo.
  echo [outbox]
  echo max_pending_events = 5000
  echo max_files = 20000
  echo max_bytes = 268435456
  echo.
  echo [collector]
  echo id = %COMPUTERNAME%
  echo shop_id = %SHOP_ID%
  echo operator_account = %OPERATOR%
  echo platform = taobao
  echo.
  echo [shops]
  echo # Optional per-account or per-seller shop mappings
  echo # account:tb940472610424 = 391610546
  echo # seller:2218407736478 = 391610546
  echo.
  echo [memory]
  echo enabled = true
  echo process_names = Qianniu,qianniu,AliWorkbench,QianniuLikeTarget64
  echo renderer_enabled = true
  echo renderer_process_names = AliRender
  echo renderer_scan_interval_ms = 15000
  echo renderer_max_processes = 1
  echo signature_text =
  echo json_parser_enabled = true
  echo fast_interval_ms = 250
  echo slow_interval_ms = 5000
  echo full_interval_ms = 15000
  echo fast_hold_ms = 30000
  echo max_chunk_bytes = 8388608
  echo max_hot_window_bytes = 4194304
  echo max_events_per_full_scan = 2000
  echo max_seen_events = 100000
  echo.
  echo [uia]
  echo enabled = true
  echo poll_interval_ms = 1000
  echo max_nodes = 240
  echo.
  echo [file]
  echo enabled = false
  echo paths =
  echo.
  echo [udp]
  echo enabled = false
  echo port = 0
  echo.
  echo [log]
  echo directory = %INSTALL_DIR%\logs
) > "%CONFIG_FILE%"

schtasks /create /tn "CS Agent Qianniu Collector" /tr "\"%INSTALL_DIR%\csagent-collector.exe\" -c \"%CONFIG_FILE%\"" /sc minute /mo 1 /it /f
if errorlevel 1 exit /b 1
schtasks /run /tn "CS Agent Qianniu Collector"
echo Installed. Config: %CONFIG_FILE%
endlocal
