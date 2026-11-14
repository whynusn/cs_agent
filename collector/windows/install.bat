@echo off
setlocal enabledelayedexpansion

set INSTALL_DIR=%LOCALAPPDATA%\CsAgent\collector
set CONFIG_FILE=%INSTALL_DIR%\collector.ini
set SOURCE_DIR=%~dp0

if not exist "%SOURCE_DIR%QianniuCollector.exe" (
  call "%SOURCE_DIR%build.bat"
  if errorlevel 1 exit /b 1
)

if not exist "%INSTALL_DIR%" mkdir "%INSTALL_DIR%"
copy /y "%SOURCE_DIR%QianniuCollector.exe" "%INSTALL_DIR%\QianniuCollector.exe" >nul

echo CS Agent local collector installation
set SERVER_URL=http://127.0.0.1:8765
set SHOP_ID=
set OPERATOR=
set TOKEN=
set /p SERVER_URL=Server URL [%SERVER_URL%]: 
set /p SHOP_ID=Shop ID (required): 
set /p OPERATOR=Operator account [%USERNAME%]: 
set /p TOKEN=Collector token (optional): 

if "%SHOP_ID%"=="" (
  echo Shop ID is required.
  exit /b 1
)
if "%OPERATOR%"=="" set OPERATOR=%USERNAME%

(
  echo [server]
  echo url = %SERVER_URL%
  echo token = %TOKEN%
  echo timeout_ms = 8000
  echo heartbeat_interval_ms = 30000
  echo retry_delay_ms = 2000
  echo.
  echo [collector]
  echo id = %COMPUTERNAME%
  echo shop_id = %SHOP_ID%
  echo operator_account = %OPERATOR%
  echo platform = taobao
  echo.
  echo [memory]
  echo enabled = true
  echo process_names = AliWorkbench,AliWorkbenchHelper,windmillworker,Qianniu,qianniu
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

schtasks /create /tn "CS Agent Qianniu Collector" /tr "\"%INSTALL_DIR%\QianniuCollector.exe\" -c \"%INSTALL_DIR%\collector.ini\"" /sc minute /mo 1 /it /f
if errorlevel 1 exit /b 1
schtasks /run /tn "CS Agent Qianniu Collector"
echo Installed. Config: %CONFIG_FILE%
endlocal
