@echo off
setlocal
cd /d "%~dp0"
dotnet build QianniuOverlay.csproj -c Release
if errorlevel 1 exit /b 1
dotnet publish QianniuOverlay.csproj -c Release -r win-x64 --self-contained false -o publish
if errorlevel 1 exit /b 1
echo Built: %~dp0publish\QianniuOverlay.exe
