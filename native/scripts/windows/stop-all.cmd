@echo off
setlocal
taskkill /im csagent-collector.exe /f >nul 2>&1
taskkill /im csagent-agent.exe /f >nul 2>&1
echo CS Agent native processes stopped.
