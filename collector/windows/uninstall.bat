@echo off
schtasks /end /tn "CS Agent Qianniu Collector" >nul 2>&1
schtasks /delete /tn "CS Agent Qianniu Collector" /f >nul 2>&1
taskkill /IM QianniuCollector.exe /F >nul 2>&1
echo Collector task stopped and removed. Files were left in place.
