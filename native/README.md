# 原生端手册：采集与呈现（Windows）

本目录是客户服务机上的原生实现：两个 Rust 进程，无 Python 运行时、无 WebView、无本地模型、无向量库。

- **`csagent-collector.exe`（采集）**：只读采集千牛的消息、订单/物流事实、AliRender 订单卡片与图片附件，标准化为 v1 事件，经有界 outbox 投递到本机 agent。
- **`csagent-agent.exe`（接入 + 呈现）**：本地 HTTP 服务与 SQLite 会话存储、千牛焦点裁决、原生悬浮窗 v2、以及面向决策服务端的 T4/T5/T7 relay。

产品定位与三角色协作见 [docs/客服决策辅助系统-整体方案与实施计划.md](../docs/客服决策辅助系统-整体方案与实施计划.md)；采集通道细节见 [docs/千牛接入系统设计方案.md](../docs/千牛接入系统设计方案.md)。

---

## 1. 采集进程 `csagent-collector.exe`

### 1.1 采集内容

| 数据 | 来源 | 实现要点 |
| --- | --- | --- |
| 买家消息 | `AliWorkbench` 主进程私有堆的 msgpack 聊天记录 | 扫描所有匹配的千牛进程（多开/多账号），按 PID 独立维护热/温窗口、页哈希、去重与身份；冷启动全量扫描所有可读私有区域（最小 64KB）；热窗口围绕命中地址取小窗口（默认上限 512KB，最多 6 个）；温区轮扫 + 新区域变化即时扫描；周期全量恢复扫描默认 60s；从 mid 派生 `event_id` |
| 订单/物流事实 | 内存中的 `reception.detail.get` 响应 | 解析 `tradeSimpleList[]`、`bizOrderId`、`logisticsStatus`/`payStatus`、`modifiedTime`、买家映射；支持 `seller_id` 配置与学习；只输出白名单字段 |
| 订单卡片 | `AliRender` 进程内存中的 `trade.query` JSONP 响应 | 后台 renderer 扫描线程（默认开启、默认间隔 15s）；请求-响应通过 `callback + encryptId/securityBuyerUid` 绑定；支持 UTF-8/UTF-16、pending 缓存、回调复用按 `t` 选新；只输出金额、商品项、付款/创建时间等白名单字段 |
| 图片附件 | 聊天记录中的附件 | 采集附件元数据与清理后的 URL（不下载图片字节）；控制台/手工可上传到 `POST /v1/attachments/{att_id}` |
| 客服出站消息 | 同一消息通道 | 推导角色与方向；出站消息不单独触发决策 |

### 1.2 触发与调度

- 内存扫描按快速档（默认 250ms）/ 慢速档（默认 2s）自适应；热区 + 温区轮扫，新出现/增长的内存区域约 1s 内检测并立即扫描；
- 全量恢复扫描默认 60s，保留页哈希缓存，只解析变化块；
- UIA、可选文件模式（`[file] paths`）与可选 UDP 端口可立即唤醒扫描；
- 目标进程重启或热区失效时执行全量扫描并重新选区；多开时每个千牛 PID 独立选区、独立身份发现，进程退出后清理对应状态；
- 单实例命名互斥锁基于 `collector.id`，防止计划任务拉起重复实例；
- 日志按 10MiB 轮转，只记录事件 ID、计数与状态码，不记录消息正文。

### 1.3 配置

配置查找顺序：`-c collector.ini` / `--config collector.ini` → 可执行文件旁 → `%LOCALAPPDATA%\CsAgent\collector.ini` → 当前目录。`CS_AGENT_*` 环境变量保持兼容，但已有 ini 时 ini 中的值优先（部署时以 ini 为准，或删除 ini 让环境变量生效）。

关键配置项（完整样例见 `csagent-collector/collector.ini.example`）：

| 段 | 键 | 说明 |
| --- | --- | --- |
| `[server]` | `url` / `token` / `timeout_ms` / `heartbeat_interval_ms` / `retry_delay_ms` | 服务端地址与鉴权、超时、心跳、重试间隔 |
| `[outbox]` | `max_pending_events` / `max_files` / `max_bytes` | 内存队列与磁盘 outbox 上限；超限时最旧事件移入 `outbox/overflow` |
| `[collector]` | `id` / `shop_id` / `operator_account` / `platform` | 采集实例与兜底客服身份；`shop_id` 可留空，由服务端 collector token 绑定店铺 |
| `[shops]` | `account:<账号> = <shop_id>` / `seller:<seller_id> = <shop_id>` | 多店铺机器上的账号/卖家到店铺映射；也支持 `CS_AGENT_SHOP_MAP` 环境变量（逗号/分号分隔） |
| `[memory]` | `enabled` / `process_names` / `renderer_*` / `fast_interval_ms` / `full_interval_ms` / `max_hot_window_bytes` / `max_events_per_full_scan` | 内存与 renderer 扫描参数 |
| `[uia]` | `enabled` / `poll_interval_ms` / `max_nodes` | UIA 轮询（当前千牛 CEF 无消息列表信号，仅保留） |
| `[file]` / `[udp]` | `enabled` / `paths` / `port` | 可选外部触发源，默认关闭 |

### 1.4 投递协议

- 事件逐条 `POST /v1/platform/events/batch`，头带 `X-Collector-Id`、`X-Collector-Token`，有兜底 `shop_id` 时带 `X-Shop-Id`；
- 成功删除 outbox 文件；失败按 `server.retry_delay_ms` 重试；
- 心跳 `POST /v1/platform/collectors/heartbeat` 上报版本、计数、内存扫描统计、renderer 与 UIA 状态，以及每个千牛进程的 PID、账号、店铺和扫描摘要；
- 单条投递保证一个坏事件不会毒化整批。

### 1.5 安装与更新

- **推荐：双击 `csagent-collector-setup-<version>-win-x64.exe`**。安装/更新到 `%LOCALAPPDATA%\CsAgent\native-collector`，停止旧进程后原地替换 `csagent-collector.exe`，保留已有 `collector.ini`（不存在时从示例生成），幂等更新每分钟交互式计划任务 `CS Agent Qianniu Collector` 并立即启动采集器；支持静默参数 `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`。卸载会停止进程并移除计划任务，保留 `collector.ini` 和日志。
- 无安装包时仍可用 `install-collector.cmd` 首次安装、`uninstall-collector.cmd` 停止并移除任务；`shop_id` 可留空，由服务端 collector token 绑定店铺。
- 随 agent 一起运行：桌面双击 `run-all.vbs`（无空控制台窗口）；`run-all.cmd` 用于控制台诊断；`stop-all.cmd` 停止。

---

## 2. 接入与呈现进程 `csagent-agent.exe`

### 2.1 职责

- 本地 HTTP 服务（默认 `127.0.0.1:8765`）：
  - `GET /healthz`
  - `POST /v1/platform/events/batch`、`POST /v1/platform/collectors/heartbeat`、`GET /v1/platform/collectors`
  - `GET /v1/sessions`、`GET /v1/sessions/{session_id}/messages`
  - `POST /v1/sessions/focus/resolve`（只匹配，不创建会话）
  - `GET /v1/overlay/focus`、`GET /v1/overlay/focus/history`、`POST /v1/overlay/focus/verbose-log`
  - `GET /v1/overlay/pushes?since=0&token=...`
- 本地 SQLite：会话、消息、事件去重、推送缓存（区分 `origin=server` 与本地推送两套 sequence 命名空间）、焦点历史；WAL 模式，4MiB page cache，禁用 mmap 以控制 RSS。
- 焦点裁决：只决定悬浮窗展示哪个会话；未匹配时清空卡片并显示“等待千牛会话/暂无采集记录”，绝不显示全局最新 push。

### 2.2 焦点通道

- **主通道 `app.log`**：监听千牛日志中的 `SetActiveCid` / `im.uiutil.onConversationChange`。使用异步 `ReadDirectoryChangesW` + `OVERLAPPED` 事件并过滤到 `app.log`，`FindFirstChangeNotificationW` 作为回退（`CS_AGENT_FOCUS_WATCH_MODE=auto|rdcw|find-first`）。完整日志行与未刷盘尾部中的完整标记都会立即处理；日志偏移由单一 `LogReader` 独占。
- **兜底轮询**：`CS_AGENT_FOCUS_LOG_POLL_INTERVAL_MS`（默认 250ms），文件长度不变时立即返回。
- **UIA 辅助**：`CS_AGENT_FOCUS_UIA_ASSIST_INTERVAL_MS`（0 关闭；打包脚本 250ms）订阅 `ElementSelected / IsSelected / StructureChanged / FocusChanged`，仅作早期提示，永不主动清空焦点；当前千牛 CEF 不发选择事件。
- **内存日志探针（默认关闭）**：`CS_AGENT_FOCUS_MEMORY_ASSIST=1` 时轮询千牛待刷盘日志缓冲，可在日志落盘前约 70–120ms 看到 `SetActiveCid`；候选区域每 30s 重新发现，trace 只记录会话 ID 与日志 uptime。
- **CDP（预留，默认关闭）**：`CS_AGENT_FOCUS_CDP_ENABLED`；当前千牛版本启动器不透传调试端口，无法使用。
- 焦点变化立即向悬浮窗发送刷新消息；没有周期性悬浮窗轮询。详细焦点日志可用 `CS_AGENT_FOCUS_VERBOSE_LOG=1` 或 `POST /v1/overlay/focus/verbose-log?enabled=1&token=...` 开启，并追加到 SQLite 旁的 `focus-verbose.log`。

### 2.3 原生悬浮窗 v2（Direct2D / DirectWrite）

- Win32 置顶暗色卡片，可拖拽、DPI 感知；折叠 400×280，展开 400×516；展开/收起带平滑动效。
- **折叠态**：状态点与状态文案（待回复 / 需人工确认 / 等待买家消息）、客户消息摘要、可编辑草稿、草稿版本切换（多版本）、确认项轮播（最多 4 条，可前后切换）、证据/风险计数、复制/忽略/关闭、展开按钮。
- **展开态**：多客户总览（最多 24 个最近会话，显示 5 行，按最近活动排序）；点击某行只预览该客户卡片，不改变焦点绑定；再点一次或焦点匹配回到当前会话；当前焦点高亮。
- **两段式复制门禁**：若当前卡片 `requires_ack`、存在确认项，或草稿含 `XX元` / `XX市` / `XX县` / `{...}` 占位符，第一次点击“复制”只进入确认武装态（不写剪贴板、不回传动作），第二次点击才复制并回传 `copy`；干净草稿一次复制。
- **忽略**清空当前草稿并回传 `dismiss`；**关闭**只销毁窗口。不自动发送、不修改千牛。
- 确认项来自服务端 push 的 `operator_signals`（`requires_ack` 或 warning/high）、`missing_facts`、`reply_cautions`，去重后最多 4 条；`risk_flags` 与 `evidence_ids` 显示为计数。
- `--preview-overlay` 启动参数可渲染确定性的多客户预览状态（CI 用 `scripts/capture-overlay-preview.ps1` 截图）。

### 2.4 Agent → 服务端 Relay（T4 / T5 / T7）

设置 `CS_AGENT_RELAY_URL` 后启用三条 relay 线程；未设置（打包默认）为纯本地运行。

- **T4 事件上行**（`relay/uplink.rs`）：本地接收的批次先写入崩溃安全 relay outbox（内存 FIFO 索引，避免每次投递扫描目录），再 POST `/v1/platform/events/batch`（同样带 `X-Collector-Token/-Id/-Shop-Id`）。2xx 且无逐事件拒绝删除；4xx 或逐事件拒绝进死信；5xx/网络错误指数退避重试（上限 30s）。
- **T5 草稿 WebSocket**（`relay/drafts_ws.rs`）：同步 `tungstenite` 客户端连接 `/v1/overlay/ws?last_cursor=...`，通过 `X-Overlay-Token` 请求头鉴权（token 不再放进 URL），发送每个已知会话的 `cache_state`，回放遗漏 push，把决策 push 缓存到本地 SQLite；属于当前焦点会话时立即刷新悬浮窗；回传 `ack` 与 `action`；断线退避重连，ping 保活。
- **T7 焦点历史**（`relay/focus_report.rs`）：把审计轨迹中的焦点 trace 批量 POST 到 `/v1/agent/focus-history`，间隔 `CS_AGENT_FOCUS_REPORT_INTERVAL_MS`。
- relay 日志只记录计数与状态码，不记录 payload 或 token。

环境变量：

| 变量 | 默认 | 用途 |
| --- | --- | --- |
| `CS_AGENT_RELAY_URL` | 未设置 | 决策服务基址；未设置则关闭 relay |
| `CS_AGENT_RELAY_OUTBOX_DIR` | `<data dir>/relay-outbox` | T4 崩溃安全 spool |
| `CS_AGENT_RELAY_WS_ENABLED` | `true` | 启用 T5 WS 客户端 |
| `CS_AGENT_FOCUS_REPORT_INTERVAL_MS` | `1500`（代码）/ `5000`（打包脚本） | T7 上报间隔（1000–300000） |

### 2.5 其他 agent 环境变量

| 变量 | 默认 | 用途 |
| --- | --- | --- |
| `CS_AGENT_HTTP_HOST` / `CS_AGENT_HTTP_PORT` | `127.0.0.1` / `8765` | 本地 HTTP 服务 |
| `CS_AGENT_DATA_DIR` / `CS_AGENT_DATABASE_PATH` | `%LOCALAPPDATA%\CsAgent\native-agent` | 数据目录与 SQLite |
| `CS_AGENT_COLLECTOR_TOKEN` / `CS_AGENT_OVERLAY_TOKEN` | 开发默认值 | 采集与悬浮窗鉴权 |
| `CS_AGENT_PLATFORM` / `CS_AGENT_SHOP_ID` / `CS_AGENT_OPERATOR_ACCOUNT` | `taobao` / `unknown-shop` / 自动发现 | 会话身份 |
| `CS_AGENT_QIANNIU_LOG_PATH` | 公共文档目录 `AliWorkbenchData\System\log\app.log` | 焦点日志路径 |
| `CS_AGENT_FOCUS_PROCESS_NAMES` | `AliWorkbench,AliWorkbenchHelper,Qianniu` | 焦点目标进程 |
| `CS_AGENT_FOCUS_POLL_INTERVAL_MS` | `250` | UIA 轮询间隔 |
| `CS_AGENT_FOCUS_VERBOSE_LOG` | `0` | 焦点详细日志 |

> 开发脚本与打包配置中的默认 token（`local-dev-token` / `local-overlay-token`）仅用于本地联调，真实部署前必须替换为强随机值。

---

## 3. 部署与运行

1. 把打包目录复制到客服机（或通过 `scripts/deploy-windows.sh` 部署到 Windows VM）；
2. 桌面双击 `run-all.vbs` 启动两个进程（避免空控制台窗口）；
3. `run-all.cmd` 仅用于控制台诊断；`stop-all.cmd` 停止；
4. 采集器单独部署/升级优先双击 `csagent-collector-setup-<version>-win-x64.exe`；无安装包时使用 `install-collector.cmd` / `uninstall-collector.cmd`；
5. 跨机部署时设置 `CS_AGENT_RELAY_URL` 指向决策服务端；单机联调指向本机服务端；
6. 经 ssh `Start-Process` 启动的进程会随 ssh 会话关闭被回收，请使用计划任务或桌面双击启动。

---

## 4. 构建与 CI

```bash
cd native
./scripts/build-windows.sh    # fmt / test / clippy → cargo xwin 构建 Windows release 并打包到 dist/
./scripts/deploy-windows.sh   # 复制到本地 Windows VM（可用 WIN_HOST/WIN_PORT/WIN_USER/WIN_TARGET_DIR 覆盖）
```

CI（`.github/workflows/ci.yml`）：

- Linux：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`；
- Windows（`windows-2022`）：`cargo test --workspace`（覆盖 `#[cfg(windows)]`）、MSVC release 构建、`package-windows.ps1` 生成版本化 zip + Inno Setup 安装/更新 exe + SHA-256 校验文件、`verify-windows-installer.ps1` 静默验证安装/幂等更新/卸载、`capture-overlay-preview.ps1` 生成悬浮窗预览截图产物。

契约测试：`csagent-proto/tests/contract_schemas.rs` 用 `include_str!` 引入 `schemas/v1` 与共享 fixture（`tests/fixtures/qianniu_events.jsonl`），与 Python 侧校验共同保证协议不漂移。

---

## 5. 已知边界

- **`shop_id` 归属**：服务端 `CS_AGENT_COLLECTOR_TOKENS=token=shop_id` 绑定的 token 会把该采集器的事件统一归到绑定店铺；多店铺机器使用 `token=*` 时需在 `[shops]` 配置账号或 `seller_id` 到店铺的映射。无法匹配映射且没有绑定 token 的事件会被服务端拒绝，不会静默写入 `unknown-shop`。
- **消息覆盖**：只能采集进入过千牛进程内存且被现有解析器识别的消息；切换到未加载过的会话时没有历史回填，多开/多账号也只是对运行中各千牛进程做尽力扫描，不保证不漏。
- **焦点延迟**：日志通道的延迟下限由千牛自身刷盘周期决定（活跃约 1s，空闲 3–10s）；日志落盘后 agent 处理 <50ms。
- **UIA / CDP**：当前千牛版本不可用，仅保留诊断/预留。
- **订单卡片**：只处理结构化 `trade.query` JSONP；碎片化卡片与真实物流详情未处理。
- **发送**：不自动发送，客服复制后自行粘贴发送。

## 6. 后端 `csagent-server`（Rust）

`native/csagent-server` 单 crate、单进程、5 模块后端，落地最终工作流 `Prepare -> 单 LLM 节点 -> Authorize & Verify -> Publish`，并已补齐：

- 确定性知识检索/策略内核/草稿护栏、OpenAI-compatible LLM 客户端、SQLite 决策/会话/事实/协商状态/审计/知识治理持久化；
- T4 事件批量接入与逐事件去重/拒绝、collector 心跳、T7 焦点历史上行；
- T5 同端口 Overlay WebSocket（回放、cursor/sync、focus、ack/action、ping/pong）与 Overlay HTTP pushes/recent-cache/action；
- 知识导入/提案/审批/拒绝/历史/发布与运行时知识包热更新；
- 决策 SSE 流式输出、API/collector/overlay token 鉴权；支持 `CS_AGENT_COLLECTOR_TOKENS=token=shop_id` 多商家 token 绑定，按 token 归属店铺，会话/知识按 `shop_id` 隔离；
- 后台自动决策队列与 Overlay 推送；同批次同会话合并到最新 revision。

构建、运行、环境变量、完整接口、鉴权规则、压测记录与当前边界见 [csagent-server/README.md](csagent-server/README.md)。

CI 会运行 `cargo fmt/clippy/test --workspace`（当前 Rust workspace 143 passed，其中 `csagent-server` 22 个测试），并分别打包 Linux / Windows 服务端二进制 artifact。
