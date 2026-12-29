# CS Agent

**给客服生成有依据的回复草稿并悬浮提示。**

客服在千牛里点开哪个买家会话，悬浮窗就显示哪个会话的回复草稿——附带店铺规则依据、风险提示和需要人工确认的项；客服确认、按需填写授权金额或物流槽位、复制后自己发送。系统不接管千牛、不自动发送、不替客服做金额决定。

## 三角色协作

```text
采集 Capture（客户机）          决策 Decision（服务端）           呈现 Present（客户机）
┌──────────────────────┐       ┌──────────────────────────┐     ┌──────────────────────────┐
│ 千牛客户端            │       │ 事件接入与会话（revision） │     │ 焦点裁决（app.log 主通道）│
│   ↓ 内存/日志/渲染进程 │       │   ↓                      │     │   ↓                      │
│ csagent-collector.exe │──T3──▶│ 调度器（合并/防陈旧/兜底） │     │ 本地推送缓存（T5 WS）     │
│   ↓ 标准事件 v1       │       │   ↓                      │     │   ↓                      │
│ csagent-agent.exe     │──T4──▶│ Hybrid 运行时             │     │ 原生悬浮窗 v2            │
│   本地 SQLite/outbox  │       │  SOP→检索→工具→文案→护栏  │     │  草稿/多版本/确认项/门禁  │
│                       │◀──T5──│   ↓                      │     │   ↓                      │
│                       │──T7──▶│ Overlay 推送网关 / 审计   │     │ 客服：确认→复制→自行发送  │
└──────────────────────┘       └──────────────────────────┘     └──────────────────────────┘
```

- **采集**只读地看见现场：千牛消息、订单/物流事实、AliRender 订单卡片、图片附件、会话焦点，标准化为 v1 事件。
- **决策**把事实 + 已发布知识 + 会话状态变成草稿：确定性 SOP 状态机、知识检索、受控工具、独立文案生成、输出护栏与确认项。
- **呈现**在正确时刻展示正确会话的草稿：焦点绑定、本地缓存乐观渲染、多版本与确认项轮播、两段式复制门禁、多客户总览。

更完整的定位、契约与设计见[整体方案](docs/客服决策辅助系统-整体方案与实施计划.md)，可视化架构见[docs/architecture.html](docs/architecture.html)。

## 当前状态（2026-12-30）

- 分支 `feat/final-backend-design-and-knowledge-tests`，PR #7（未合并）；主干 `main` @ `1c5458e`。
- 本地测试：Python `186 passed`；Rust workspace `140 passed`（含 `csagent-server` 的 6 golden + 7 workflow/API + 7 全链路集成测试）；知识抽取/注入黄金集见 `tests/fixtures/knowledge_golden_set.json`。
- `native/csagent-server` Rust 后端已补齐核心链路：`Prepare → 单 LLM 节点 → Authorize & Verify → Publish`、确定性检索/策略内核/护栏、T4 事件批量接入与去重、会话/消息/事实/协商状态持久化、知识导入/提案/审批/拒绝/历史/热更新、T5 同端口 Overlay WebSocket/HTTP 推送与 ack/action、SSE 流式输出、collector/overlay/API token 鉴权、后台自动决策队列与模板兜底；详见 [csagent-server/README.md](native/csagent-server/README.md)。
- 压测记录（本地 Linux release、无外部 LLM、回环）：5000 事件/1000 会话/1000 决策推送约 2.6s 完成，50 并发 SSE 约 0.07s，RSS 基线约 6.5MB、峰值约 11.6MB；详见服务端 README 的压测章节与边界说明。
- 真实千牛已验证：消息内存采集、焦点日志通道、订单 `reception.detail.get`、`AliRender` 订单卡片、T4/T5/T7 relay 协议形状；Windows 原生端由 CI 构建/测试/打包。
- 下一步重点：修 `shop_id` 配置（历史误用买家 ID，应为 `391610546`）、真实 Windows 千牛端到端切换与长时间 soak、真实对话评测集与协商阶梯校准。详见[实施进度与验收基线](docs/实施进度与验收基线.md)。

## 目录结构

| 路径 | 内容 |
| --- | --- |
| `src/cs_agent/` | 服务端：FastAPI 路由、事件接入、决策运行时、知识编译/审批/检索、LLM 网关、Overlay 推送、SQLite 存储 |
| `native/` | 原生端与后端（Rust）：`csagent-collector` 采集、`csagent-agent` 接入/焦点/悬浮窗/relay、`csagent-proto` 契约类型、`csagent-server` 单进程后端、Windows 打包脚本 |
| `console/` | Vite + 原生 TypeScript 管理控制台（总览、会话、采集器、知识审批、知识管理、决策调试、日志、模型设置） |
| `schemas/v1/` | 标准事件、批量响应、会话解析、Overlay push 的 JSON Schema |
| `tests/` | 186 个 Python 测试与共享 fixture（含知识抽取/注入黄金集） |
| `tools/` | 模拟采集器 `event_simulator.py` 等 |
| `docs/` | 方案、架构、采集、知识、进度与验收文档 |
| `collector_lab/` | 采集通道选型实验与基准数据 |
| `docs/reference/样例知识源/` | 样例 Excel 规则表（58 条有效记录） |

## 快速开始

### 1. 启动服务端

```bash
uv sync
uv run uvicorn cs_agent.main:app --host 127.0.0.1 --port 8765
```

- 默认数据库：`data/cs_agent.sqlite3`（`CS_AGENT_DB_PATH` 可改）；
- 日志：`data/logs/cs-agent.jsonl`（脱敏 JSONL）；
- 首次启动自动写入一组 `builtin_fallback` 通用话术与 SOP；
- 导入样例知识（草稿，需审批后生效）：

```bash
curl -X POST 'http://127.0.0.1:8765/v1/knowledge/import/xlsx' \
  -F 'file=@docs/reference/样例知识源/家具电商售后AI客服规则表.xlsx'
```

- 管理控制台已构建到 `console/dist`，FastAPI 直接托管，打开 `http://127.0.0.1:8765/`。重新构建：

```bash
cd console && bun install && bun run build
```

### 2. 模拟采集（无需真实千牛）

```bash
uv run python tools/event_simulator.py --server http://127.0.0.1:8765 --dry-run
uv run python tools/event_simulator.py --server http://127.0.0.1:8765
```

fixture 位于 `tests/fixtures/qianniu_events.jsonl`，覆盖文本、图片、订单、物流、少件等场景。

### 3. 手动决策请求

```bash
curl -X POST http://127.0.0.1:8765/v1/context/decision \
  -H 'Content-Type: application/json' \
  -d '{
    "platform": "taobao",
    "shop_id": "391610546",
    "conversation_id": "conv-demo-1",
    "message": "床架有划痕，怎么处理？",
    "reply_count": 2
  }'
```

### 4. Windows 原生端

```bash
cd native
./scripts/build-windows.sh     # fmt/test/clippy + cargo xwin 构建 release 并打包
./scripts/deploy-windows.sh    # 部署到本地 Windows VM
```

客服机上双击 `run-all.vbs` 启动 `csagent-agent.exe` 与 `csagent-collector.exe`；采集器单独安装用 `install-collector.cmd`。原生端配置、焦点通道、悬浮窗交互与 relay 环境变量见[native/README.md](native/README.md)。

## 关键能力

- **标准事件协议 v1**：`POST /v1/platform/events/batch` 逐事件返回 `accepted / duplicates / rejected`；`event_id` 与 `idempotency_key` 双重去重；死信隔离与回放；
- **规范会话**：`platform + shop_id + account_id + conversation_id` → `session_key` + UUIDv7 `session_id`；`provisional/ambiguous/stale`；`revision` 防陈旧；
- **知识编译与审批**：Excel 按性质编译为 `always_on / contextual / reference_only`，支持 `slot_fill / paraphrase`、意图绑定、槽位映射、风险标记；草稿审批、更新提案、版本历史、`snap_` 快照、幂等导入；
- **单一 Hybrid 决策运行时**：`load_context → negotiation_sop → retrieve_knowledge → collect_tools → generate_copy → output_guardrails`，无运行时开关；补偿阶梯与退货解锁状态机；受控工具（内置订单事实查询、按需知识检索、可配置 HTTP/Python 工具）；独立文案生成（多版本、流式、本地模板回退）；确定性护栏；
- **调度与防陈旧**：静默窗口（焦点会话缩短为 1/3）、最大等待、并发上限、聚焦优先、旧 revision 丢弃、超时安全兜底草稿；
- **LLM 网关**：多端点（OpenAI-compatible / Ollama）、能力匹配、优先级、熔断、回退、多模态、NDJSON 流、调用审计；多端点用 `api_key_env` 引用环境变量，接口与日志不回显密钥；
- **Overlay 推送**：WS + `cache_state` 对账回放、recent-cache、动作回执、push 过期/替换键；
- **原生悬浮窗 v2**：Direct2D/DirectWrite 自绘、多版本切换、确认项轮播、两段式复制门禁、多客户总览、平滑动效；不自动发送；
- **管理控制台**：总览、会话接入、采集器、知识审批、知识管理、决策调试（SSE 流式）、运行日志、模型设置。

## 关键配置

| 变量 | 默认 | 用途 |
| --- | --- | --- |
| `CS_AGENT_DB_PATH` | `data/cs_agent.sqlite3` | 服务端数据库 |
| `CS_AGENT_COLLECTOR_TOKEN` | 开发默认 | 采集器鉴权 |
| `CS_AGENT_OVERLAY_TOKEN` | 开发默认 | Overlay WS/HTTP 鉴权 |
| `CS_AGENT_CONTEXT_MAX_CHARS` | `48000` | 模型上下文 JSON 字符上限（0 关闭裁剪） |
| `CS_AGENT_RAW_HISTORY_MAX_CHARS` / `CS_AGENT_RAW_HISTORY_MAX_ITEMS` | `32000` / `600` | 原文历史窗口；超出部分压缩为滚动摘要 |
| `CS_AGENT_DECISION_QUIET_WINDOW_MS` / `MAX_WAIT_MS` / `MAX_CONCURRENT` / `TIMEOUT_MS` | `1200` / `4000` / `4` / `20000` | 调度参数 |
| `CS_AGENT_AUTO_REPLY_COUNT` | `2` | 自动决策默认生成版本数（1–4） |
| `CS_AGENT_FACT_RECOMPUTE_COOLDOWN_S` | `10` | 事实变化刷新草稿冷却 |
| `CS_AGENT_HTTP_TOOLS` | 未设置 | 外部 HTTP 工具 JSON 配置 |
| `CS_AGENT_RELAY_URL` | 未设置 | agent 是否启用 T4/T5/T7 relay |

## 文档地图

| 文档 | 内容 |
| --- | --- |
| [整体方案与实施计划](docs/客服决策辅助系统-整体方案与实施计划.md) | 第一性原理、三角色协作、端到端旅程、知识/决策/呈现规范、评测、路线图、需求矩阵 |
| [最终后端架构与工作流设计](docs/最终后端架构与工作流设计.md) | 商议后的最终工作流（Prepare → 单 LLM 节点 → Authorize & Verify → Publish）、知识层抽取/注入、Rust 单 crate 5 模块框架、TDD 黄金集 |
| [系统架构与技术选型](docs/三层系统架构与技术选型.md) | 进程与服务边界、协议、存储、技术选型理由、被否决方案、性能口径、演进路径 |
| [千牛接入：采集角色设计](docs/千牛接入系统设计方案.md) | 采集对象与通道、焦点、消息/订单/卡片/附件、身份、协议、配置、延迟真相、已知缺口 |
| [知识沉淀器](docs/知识沉淀器-通用设计方案.md) | 知识单元模型、Excel 编译流水线、58 行映射、审批/版本/快照、检索消费、扩展 |
| [实施进度与验收基线](docs/实施进度与验收基线.md) | 三角色完成度、里程碑、验收证据、测试/CI 基线、缺口与下一阶段 |
| [知识库待核与逐条核实提示词](docs/知识库待核与逐条核实提示词.md) | 按当前编译器输出生成的 58 条待核清单与审核 AI 工作指令 |
| [系统设计复审与平台接入调研](docs/系统设计复审与平台接入调研.md) | 调研结论、八条设计修正的落位、平台候选与来源 |
| [architecture.html](docs/architecture.html) | 可视化三角色协作架构图（可缩放/拖拽） |
| [native/README.md](native/README.md) | 原生采集/呈现进程配置、焦点、悬浮窗、relay、部署与构建 |
| [千牛WebSocket接入深度分析](docs/千牛WebSocket接入深度分析.md) / [诊断记录](docs/千牛WebSocket接入诊断与下一步方案.md) | 已归档：为什么放弃 WebSocket/浏览器路线 |
| [第三方来源与复用边界](docs/third_party/qianniu-adapter-sources.md) | 已归档：早期协议参考与许可边界 |
| [采集通道实验报告](collector_lab/BENCHMARK_RESULTS.md) | 采集方案选型实测数据 |

## 测试

```bash
uv run --frozen pytest -q              # Python：186 passed
uvx ruff check src tests               # lint
cd console && pnpm build               # tsc + vite
cd native && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace   # Rust：140 passed
```
