Option Explicit

Dim shell, env, folder
Set shell = CreateObject("WScript.Shell")
folder = Left(WScript.ScriptFullName, InStrRev(WScript.ScriptFullName, "\"))
Set env = shell.Environment("PROCESS")

env("CS_AGENT_HTTP_HOST") = "127.0.0.1"
env("CS_AGENT_HTTP_PORT") = "8765"
env("CS_AGENT_DATA_DIR") = shell.ExpandEnvironmentStrings("%LOCALAPPDATA%\CsAgent\native-agent")
env("CS_AGENT_DATABASE_PATH") = shell.ExpandEnvironmentStrings("%LOCALAPPDATA%\CsAgent\native-agent\csagent.sqlite3")
env("CS_AGENT_COLLECTOR_TOKEN") = "local-dev-token"
env("CS_AGENT_OVERLAY_TOKEN") = "local-overlay-token"
env("CS_AGENT_OPERATOR_ACCOUNT") = "tb940472610424"
env("CS_AGENT_FOCUS_PROCESS_NAMES") = "AliWorkbench,AliWorkbenchHelper,Qianniu"
env("CS_AGENT_FOCUS_POLL_INTERVAL_MS") = "250"
env("CS_AGENT_FOCUS_UIA_ASSIST_INTERVAL_MS") = "250"
env("CS_AGENT_FOCUS_MEMORY_ASSIST") = "0"
env("CS_AGENT_QIANNIU_LOG_PATH") = "C:\Users\Public\Documents\AliWorkbench\AliWorkbenchData\System\log\app.log"
env("CS_AGENT_FOCUS_LOG_POLL_INTERVAL_MS") = "250"
If Len(env("CS_AGENT_FOCUS_VERBOSE_LOG")) = 0 Then
  env("CS_AGENT_FOCUS_VERBOSE_LOG") = "0"
End If
env("CS_AGENT_FOCUS_WATCH_MODE") = "auto"

env("CS_AGENT_SERVER_URL") = "http://127.0.0.1:8765"
env("CS_AGENT_COLLECTOR_ID") = "native-collector-1"
env("CS_AGENT_PRODUCER_INSTANCE") = "native-collector-1"
env("CS_AGENT_PLATFORM") = "taobao"
env("CS_AGENT_SHOP_ID") = "unknown-shop"
env("CS_AGENT_PROCESS_NAMES") = "AliWorkbench,Qianniu"
env("CS_AGENT_SCAN_INTERVAL_MS") = "1000"
env("CS_AGENT_FULL_SCAN_INTERVAL_MS") = "60000"
env("CS_AGENT_MAX_CHUNK_BYTES") = "1048576"
env("CS_AGENT_MAX_EVENTS_PER_SCAN") = "200"
env("CS_AGENT_OUTBOX_DIR") = shell.ExpandEnvironmentStrings("%LOCALAPPDATA%\CsAgent\native-collector-outbox")

shell.CurrentDirectory = folder
shell.Run """" & folder & "csagent-agent.exe""", 1, False
WScript.Sleep 500
shell.Run """" & folder & "csagent-collector.exe""", 1, False
