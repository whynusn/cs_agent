@echo off
setlocal
set CSC=C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe
if not exist "%CSC%" set CSC=C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe
if not exist "%CSC%" (
  echo .NET Framework 4 csc.exe was not found.
  exit /b 1
)
"%CSC%" /nologo /optimize+ /target:exe /platform:anycpu ^
  /lib:"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\WPF" ^
  /r:System.dll /r:System.Core.dll /r:System.Drawing.dll ^
  /r:System.Windows.Forms.dll /r:UIAutomationClient.dll /r:UIAutomationTypes.dll ^
  /r:System.Web.Extensions.dll ^
  /out:QianniuCollector.exe "%~dp0QianniuCollector.cs"
if errorlevel 1 exit /b 1
echo Built QianniuCollector.exe
