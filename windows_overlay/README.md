# Windows Overlay Companion

这是“跟随在千牛输入框旁边的悬浮窗”第一版。它不自动替客服发送消息，只显示后端决策推送，并记录 `copy / edit / confirm / dismiss / report` 动作。

## 协议

- 拉取：`GET /v1/overlay/pushes?session_key=<key>&after_sequence=<n>&token=<token>`
- 动作：`POST /v1/overlay/pushes/{push_id}/action`，body 为 `{"action":"confirm"}`。
- 实时通道：`ws://127.0.0.1:8765/v1/overlay/ws?session_key=<key>&last_sequence=<n>&token=<token>`。
- 推送包字段：`push_id`、`session_id`、`session_key`、`decision_id`、`sequence`、`expires_at`、`replace_key`、`decision`。

当前 Companion 使用 HTTP 轮询，方便在无额外依赖时部署；协议已保留 WebSocket 通道。

## 构建和运行

在 Windows 上：

```bat
cd windows_overlay
build.bat
publish\QianniuOverlay.exe --server http://127.0.0.1:8765 --session-key v1/qianniu/... --token YOUR_TOKEN
```

也可以复制 `appsettings.example.json` 为 `appsettings.json` 后直接运行。环境变量 `CS_AGENT_SESSION_KEY`、`CS_AGENT_OVERLAY_TOKEN` 优先级高于配置文件。

## 与会话绑定

- 开发阶段可在控制台“会话接入”页复制 `session_key`，再传给 Overlay。
- 后续 Windows Companion 可通过 UIA 读取千牛当前店铺/客服/会话标识，调用 `POST /v1/sessions/resolve` 得到 `session_key`。
- `CS_AGENT_OVERLAY_TOKEN` 未配置时，本地开发允许匿名访问；生产环境必须配置随机 token。
