# csagent-server：Rust 单 crate 后端

单 crate、单进程、5 模块的后端实现，落地最终设计：

```text
Prepare（确定性） -> 单 LLM 节点 -> Authorize & Verify（确定性） -> Publish
```

同时提供与现有 `csagent-collector` / `csagent-agent` 对齐的 T4 事件上行、T5 Overlay WebSocket、T7 焦点历史上行、知识治理、会话/协商状态持久化、SSE 与鉴权。

## 模块

| 模块 | 职责 |
| --- | --- |
| `workflow/` | 四阶段编排、单 LLM 节点 prompt/解析、模板兜底、发布端口、知识包热替换 |
| `rules/` | policy pack 派生、确定性策略内核、草稿护栏与接地校验、`PriorState` 协商状态 |
| `knowledge/` | 知识包 JSON、中文 bigram BM25 + 意图/主题/优先级检索、常驻规则、查询上下文化、证据投影；知识导入/提案/审批/拒绝/历史/热更新服务 |
| `infra/` | SQLite（会话、消息、事实、事件去重、决策、Overlay 推送/动作、知识/提案/历史、审计、采集器心跳、焦点历史）、OpenAI-compatible LLM 客户端、环境配置 |
| `api/` | 同端口 HTTP + WebSocket 传输（std TCP + `tungstenite`）、路由、鉴权、SSE、决策调度、Overlay Hub、健康检查与诊断 |

## 构建与测试

```bash
cd native
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p csagent-server
cargo build --release -p csagent-server
```

服务端测试共 22 个：

- 6 个 golden：58 行分类、35 条结构化抽取、104 条检索、常驻规则/作用域/证据投影、策略内核/护栏；
- 7 个 workflow/API：单 LLM 成功、非法输出、传输失败、模板兜底、SQLite 持久化、API 路由；
- 8 个全链路集成：T4 批量入库/去重/逐事件拒绝、会话/事实/协商状态持久化与重启恢复、自动决策推送、Overlay HTTP/WS 回放/同步/焦点/ack/action、知识导入/提案/审批/拒绝/历史/热更新、SSE、采集器心跳、焦点历史、API/collector/overlay 鉴权、多商家 token 绑定与会话/知识隔离；
- 1 个配置单元测试：多商家 collector token 绑定解析。

当前仓库基线：Rust workspace **143 passed**（59 agent + 49 collector + 13 proto + 22 server）；Python **186 passed**，Ruff 通过。

## 知识包导出与导入边界

运行时消费版本化 JSON 知识包，不直接解析 Excel。Python 编译器负责离线编译：

```bash
PYTHONPATH=src .venv/bin/python tools/export_knowledge_pack.py \
  --excel docs/reference/样例知识源/家具电商售后AI客服规则表.xlsx \
  --excel-out native/csagent-server/tests/fixtures/excel_knowledge_pack.json \
  --builtin-out native/csagent-server/tests/fixtures/builtin_knowledge_pack.json
```

Rust 服务端启动时加载 `CS_AGENT_KNOWLEDGE_PACK` 并把单元灌入 SQLite（只补缺失，不覆盖已审批的运行时版本）。运行时通过 `POST /v1/knowledge/import` 导入 JSON 知识包/单元；`auto_publish=false` 生成草稿，`auto_publish=true` 直接发布；已发布单元内容变化会生成更新提案而不是直接改线上。`GET /v1/knowledge/{id}/history` 保留版本历史；审批/拒绝/归档后重建内存知识包并原子替换 `DecisionWorkflow` 使用的 pack（在途请求持有旧快照）。

## 运行

```bash
CS_AGENT_SERVER_ADDR=127.0.0.1:8765 \
CS_AGENT_DB_PATH=data/cs_agent.sqlite3 \
CS_AGENT_KNOWLEDGE_PACK=native/csagent-server/tests/fixtures/excel_knowledge_pack.json \
./native/target/release/csagent-server
```

环境变量：

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `CS_AGENT_SERVER_ADDR` | `127.0.0.1:8765` | HTTP 与 WebSocket 共用监听地址 |
| `CS_AGENT_DB_PATH` | `data/cs_agent.sqlite3` | SQLite 数据库路径 |
| `CS_AGENT_KNOWLEDGE_PACK` | 未设置（空包） | 初始知识包 JSON；未设置时可用 SQLite 中已有知识 |
| `CS_AGENT_SERVER_WORKERS` | `4` | 有界 HTTP worker 线程数（1–32）；WebSocket 使用独立连接线程 |
| `CS_AGENT_PUSH_TTL_S` | `30` | Overlay push `expires_at` TTL（5–3600 秒） |
| `CS_AGENT_COLLECTOR_TOKENS` | 空 | 多商家 token→店铺绑定，逗号/分号分隔，如 `tokenA=391610546,tokenB=222222`；`token=*` 表示 token 有效但店铺由事件 payload 指定；绑定的 token 会把事件 `shop_id` 统一归属到绑定店铺，并允许 `unknown-shop`/空 `X-Shop-Id` |
| `CS_AGENT_COLLECTOR_TOKEN` | 空（不校验） | 旧单 token 配置；未配置 `CS_AGENT_COLLECTOR_TOKENS` 时兼容使用 |
| `CS_AGENT_COLLECTOR_IDS` | 空（不限制） | 逗号分隔采集器 ID 白名单；配置后要求 `X-Collector-Id` 在白名单内（agent relay 使用 `csagent-agent`，如启用白名单需一并加入） |
| `CS_AGENT_COLLECTOR_SHOP_ID` | 空（不校验） | 旧单店铺兼容配置；新部署请改用 `CS_AGENT_COLLECTOR_TOKENS` 的 `token=shop_id` 绑定 |
| `CS_AGENT_OVERLAY_TOKEN` | 空（不校验） | Overlay HTTP/WS token；支持 `X-Overlay-Token`、`Authorization: Bearer`、WebSocket 查询参数 `token` |
| `CS_AGENT_API_TOKEN` | 空（不校验） | 决策/知识/会话/诊断 API token；支持 `X-API-Token` 或 `Authorization: Bearer` |
| `CS_AGENT_LLM_BASE_URL` | 未设置 | OpenAI-compatible 根地址；设置后启用外部 LLM |
| `CS_AGENT_LLM_MODEL` | `default` | 模型名 |
| `CS_AGENT_LLM_API_KEY` | 未设置 | Bearer token；不会写入日志 |
| `CS_AGENT_LLM_TIMEOUT_SECS` | `20` | LLM 请求超时（1–120 秒） |

鉴权默认关闭，仅适合本地/内网联调；对公网/跨机部署前必须配置 token 并在前置代理终止 TLS。

多商家部署示例：`CS_AGENT_COLLECTOR_TOKENS=tokenA=391610546,tokenB=222222`。每个 token 绑定自己的 `shop_id`，采集器可以不填 `shop_id`（客户端发送 `unknown-shop` 时由服务端按 token 归属）；会话仍按 `platform + shop_id + account_id + conversation_id` 隔离，知识检索按请求/会话的 `shop_id` 过滤。`GET /v1/sessions?shop_id=` 和 `GET /v1/knowledge?shop_id=` 支持按店铺过滤。多开采集器可以使用 `token=*` 通配 token，此时事件 payload 必须带真实 `shop_id`，由采集器侧 `[shops]` 映射负责区分账号/卖家所属店铺。

## HTTP 接口

### 运维与健康

| 方法 | 路径 | 鉴权 | 说明 |
| --- | --- | --- | --- |
| GET | `/health`、`/healthz` | 公开 | 状态、协议版本、知识数量/pack_version、决策/会话/push/collector 数量、Overlay 连接数、焦点会话、LLM 是否配置 |
| GET | `/v1/debug/overlay-hub` | API | Overlay Hub 连接统计 |
| GET | `/v1/audit?limit=` | API | 最近审计日志 |

### 采集接入与焦点

| 方法 | 路径 | 鉴权 | 说明 |
| --- | --- | --- | --- |
| POST | `/v1/platform/events/batch` | collector | 批量事件；逐事件 `accepted / duplicates / rejected`；解析失败事件也按 `VALIDATION_ERROR` 拒绝而不毒化整批 |
| POST | `/v1/platform/events` | collector | 单条标准 v1 事件；返回 `PlatformEventResponse` 形状 |
| POST | `/v1/platform/collectors/heartbeat` | collector | 采集器心跳持久化；返回 `accepted/collector_id/active_collectors` |
| GET | `/v1/platform/collectors` | API | 采集器心跳列表 |
| POST | `/v1/agent/focus-history` | collector | 原生 agent T7 焦点历史上传；解析最新焦点并广播 `focus` |
| GET | `/v1/agent/focus-history?limit=` | API | 焦点历史查询 |

事件去重使用 `event_id` 与 `idempotency_key`；接受后写入 `platform_events`、`sessions`、`session_messages`、`session_facts` 并递增会话 `revision`。客户消息（非客服出站）以及事实变化会自动提交后台决策队列；同批次同会话合并为最新 revision 一次决策。

### 会话

| 方法 | 路径 | 鉴权 | 说明 |
| --- | --- | --- | --- |
| GET | `/v1/sessions?limit=` | API | 最近会话（含 revision、latest_push_sequence、协商状态） |
| GET | `/v1/sessions/{session_id}` | API | 会话详情 + `facts` + `latest_push` |
| GET | `/v1/sessions/{session_id}/messages?limit=` | API | 会话消息（按时间顺序） |
| POST | `/v1/sessions/resolve` | API | 规范身份解析；`platform+shop_id+account_id+conversation_id` 可创建/复用 active 会话，否则返回 ambiguous 候选 |
| POST | `/v1/sessions/focus/resolve` | API | 只匹配不创建；按 conversation/account/buyer/消息文本打分返回候选 |

### 决策与 SSE

| 方法 | 路径 | 鉴权 | 说明 |
| --- | --- | --- | --- |
| POST | `/v1/decisions`、`/v1/context/decision` | API | 同步决策；可带 `session_id`/`session_key` 或匹配已有 `conversation_id` 的会话，自动补全事实/历史/协商状态并生成 Overlay push |
| GET | `/v1/decisions/{decision_id}` | API | 查询已持久化决策结果 |
| POST | `/v1/context/decision/stream` | API | SSE 流式决策 |

`POST /v1/decisions` 请求兼容原 `DecisionRequest` 字段（`tenant_id/shop_id/product_ids/conversation_id/message/history/facts/prior_state`），并额外识别 `session_id`、`session_key`、`platform` 用于会话关联。返回最终动作、草稿、兜底模板、场景/意图、SOP 阶段、金额区间、证据 ID、约束、风险标记、信号、LLM 来源与决策原因；会话关联时额外返回 `session_id/session_key/context_revision/push_id`。

SSE 事件序列：

```text
event: stage   data: {"message":"prepare"}
event: stage   data: {"message":"generate"}
event: token   data: {"text":"..."}      # 草稿按 12 字符分片
event: result  data: { ...DecisionResponse + push_id/session 字段... }
```

失败时在流内发送 `event: error`；请求校验/鉴权失败在建立流之前返回 JSON 错误。

### 知识治理

| 方法 | 路径 | 鉴权 | 说明 |
| --- | --- | --- | --- |
| GET | `/v1/knowledge?status=&tenant_id=` | API | 知识单元列表（含 `pack_version`） |
| GET | `/v1/knowledge/{knowledge_id}` | API | 单个知识单元 |
| POST | `/v1/knowledge/import`、`/v1/knowledge/import/pack` | API | JSON 知识包/单元导入；query/body `auto_publish`；已发布内容变更生成 update proposal |
| POST | `/v1/knowledge/approve-batch` | API | 批量审批草稿；可指定 `knowledge_ids`、`source_file`、`include_all_matching_drafts` |
| POST | `/v1/knowledge/proposals` | API | 创建 `create/update/archive` 提案；支持 `expected_version` 版本冲突检测（409） |
| GET | `/v1/knowledge/proposals?status=&limit=` | API | 提案列表 |
| POST | `/v1/knowledge/proposals/{proposal_id}/approve` | API | 审批并发布/归档；更新已发布版本后重建知识包 |
| POST | `/v1/knowledge/proposals/{proposal_id}/reject?reason=` | API | 拒绝提案 |
| POST | `/v1/knowledge/{knowledge_id}/approve` | API | 审批已导入草稿并热更新知识包 |
| GET | `/v1/knowledge/{knowledge_id}/history` | API | 不可变版本历史 |

### Overlay HTTP 与 WebSocket

| 方法 | 路径 | 鉴权 | 说明 |
| --- | --- | --- | --- |
| GET | `/v1/overlay/pushes?session_key=&after_sequence=&limit=` | overlay | 查询/回放 Overlay push |
| GET | `/v1/overlay/recent-cache?limit=` | overlay | 最近会话缓存引导（会话、最新消息、最新 push、pending 标记） |
| POST | `/v1/overlay/pushes/{push_id}/action` | overlay | 记录 `copy/edit/confirm/dismiss/report`；重复或不存在返回 404，非法动作 422 |
| GET | `/v1/overlay/focus` | overlay | 当前焦点会话与连接快照 |
| WS | `/v1/overlay/ws?last_cursor=&last_sequence=&session_key=` | overlay | 同端口 WebSocket；支持 header token 与 `token` 查询参数 |

WebSocket 帧协议与 Python/native 客户端一致：

- 连接后服务端按 `last_cursor` 回放全局 cursor 之后的 push；无 cursor 时按 `session_key/last_sequence` 回放；
- 客户端 `cache_state` / `sync`：按 `sessions[].last_sequence` 回放遗漏 push（`last_sequence<=0` 发送最近 5 条），或按 `last_cursor` 回放；随后返回 `sync_complete{requested_sessions,sent_pushes,max_cursor,focus_session_key,server_time}`；
- 新决策 push 格式：`type=decision`、`push_id`、`session_id`、`session_key`、`decision_id`、`cursor`、`sequence`、`expires_at`、`replace_key`、`decision{decision,reply_draft,reply_drafts,recommended_action,context_revision,...}`，可直接反序列化为 `csagent_proto::OverlayPush`；
- 客户端 `ack` / `action` 更新 acknowledged 状态并记录动作；`focus` 更新焦点并向所有连接广播 `focus`，同时返回 `focus_ack`；`ping` 返回 `pong`；
- 每会话 `sequence` 由 `session_push_counters` 单调递增，`cursor` 为全局回放顺序。

## 与 native collector/agent 的兼容性

- T4：`POST /v1/platform/events/batch` 接受 `csagent_proto::EventBatchRequest`，返回 `EventBatchResponse`；鉴权头 `X-Collector-Id/X-Shop-Id/X-Collector-Token`；
- T5：`csagent-agent` 从 `CS_AGENT_RELAY_URL` 同端口推导 `ws://.../v1/overlay/ws?last_cursor=...`，使用 `X-Overlay-Token`；服务端在同一个 HTTP 端口完成升级与推送；
- T7：`POST /v1/agent/focus-history` 接受 `{batch_id, entries}`，entries 字段 `occurred_at/session_key/state/detail/agent_id`；
- 集成测试直接使用 `csagent_proto::OverlayPush` 反序列化服务端 push，并覆盖 T4/T5/T7 的请求形状、`cache_state`/`sync_complete`/`ack`/`action`/`focus`/`ping` 流程。Windows CI 继续构建并测试 native collector/agent 二进制；真实千牛桌面端联调仍以 Windows 环境为准。

## 压测与内存记录

在本地 Linux release 构建上做了一次回环压测（无 LLM 配置，模板兜底路径）：

- 5000 条客户消息事件（100 批 × 50 条，8 并发 HTTP worker），覆盖 1000 个会话，每会话 5 条消息；
- 入库耗时约 0.80s；后台调度生成 1000 个决策、1000 条 Overlay push，总完成时间约 2.59s；
- 10 个 WebSocket 客户端按会话订阅并 ack，全部收到对应 push；
- 随后 50 个并发 SSE 决策请求约 0.07s 完成；
- 进程 RSS：启动基线约 6.46MB，压测峰值约 11.6MB，50 个 SSE 后约 13.3MB。

这是本机回环、无外部 LLM 的冒烟压测，不等同于 1C/1GB 机器上的长时间 soak 或真实模型延迟验收；当前结果表明常驻内存远低于 100MB 目标。

## 当前边界

- Rust 服务端不直接解析 Excel：Excel 需通过 `tools/export_knowledge_pack.py` 离线编译为 JSON 后再加载/导入；`/v1/knowledge/import` 只接受 JSON。
- 不包含本地 embedding 模型、向量库或重型 Agent 框架；检索保持结构化过滤 + 中文 bigram BM25 + 元数据/意图加权。向量通道仍按最终设计在评测证明漏召回后再评估。
- HTTP 传输为自带有界 worker 的同步 std TCP 实现，WebSocket 使用 `tungstenite` 同步服务端；不引入 tokio/axum。TLS 需在前置反向代理终止。
- 决策调度为单后台线程（队列合并同会话最新 revision），HTTP 请求由 `CS_AGENT_SERVER_WORKERS` 控制并发；SQLite 使用单连接 Mutex + WAL + 短事务，适合单进程部署，不是多节点共享存储。
- 协商状态机是 Rust 侧最小实现：持久化 `PriorState` 并在后续决策中复用/推进，但与 Python `sop.py` 的完整阶梯/退货解锁细节仍非逐行等价，后续以真实对话评测校准。
- 与 Python Hybrid 运行时相比，Rust 侧不包含受控工具规划、多版本文案、附件图片理解与完整上下文摘要；保持固定单 LLM 节点与确定性兜底。
- `sessions/focus/resolve` 为只读匹配；不会因焦点观察创建会话。
- 鉴权默认关闭；对公网暴露前必须配置 `CS_AGENT_COLLECTOR_TOKEN`、`CS_AGENT_OVERLAY_TOKEN`、`CS_AGENT_API_TOKEN` 等并加 TLS 终止。
- 尚未做真实千牛 Windows 机器上的端到端切换验收、长时间内存 soak 和外部 LLM 压测；CI 覆盖 Linux/Windows 构建、native 测试与打包产物。
