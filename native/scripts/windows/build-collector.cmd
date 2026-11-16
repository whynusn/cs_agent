@echo off
setlocal
where cargo >nul 2>&1
if errorlevel 1 (
  echo Rust/Cargo is required to build csagent-collector.exe.
  exit /b 1
)

cd /d "%~dp0..\.."
cargo build --release -p csagent-collector
if errorlevel 1 exit /b 1

set PACKAGE_DIR=%~dp0..\..\dist\csagent-collector
if not exist "%PACKAGE_DIR%" mkdir "%PACKAGE_DIR%"
copy /y "target\release\csagent-collector.exe" "%PACKAGE_DIR%\" >nul
copy /y "csagent-collector\collector.ini.example" "%PACKAGE_DIR%\" >nul
echo Built and packaged: %PACKAGE_DIR%\csagent-collector.exe
endlocal
