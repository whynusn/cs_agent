# csagent-server：最小 Rust 后端

单 crate、单进程的最小后端实现，按最终设计落地：

```text
Prepare（确定性） -> 单 LLM 节点 -> Authorize & Verify（确定性） -> Publish
```

## 模块

| 模块 | 职责 |
| --- | --- |
| `workflow/` | 四阶段编排、单 LLM 节点 prompt/解析、模板兜底、发布端口 |
| `rules/` | policy pack 派生、确定性策略内核、草稿护栏与接地校验 |
| `knowledge/` | 知识包 JSON、中文 bigram BM25 + 意图/主题/优先级检索、常驻规则、查询上下文化、证据投影 |
| `infra/` | SQLite 决策审计、OpenAI-compatible LLM 客户端、环境配置 |
| `api/` | 最小 HTTP 接口：健康检查、知识列表、决策执行与查询 |

## 构建与测试

```bash
cd native
cargo test -p csagent-server
cargo build --release -p csagent-server
```

测试覆盖：

- Excel 知识包 58 行分类与 35 条结构化抽取契约；
- 104 条检索黄金用例（Excel 75 + 内置 SOP 29）；
- 常驻规则去重/作用域过滤、退货锁、参考文档排除、证据投影、追问查询上下文；
- policy pack 派生、策略内核授权、草稿护栏（黑名单/内部泄漏/具体金额/提前退货）；
- 单 LLM 节点成功、非法输出、传输失败、模板兜底、SQLite 持久化与 API 路由。

## 知识包导出

运行时消费版本化 JSON 知识包，不直接解析 Excel。仓库内的 Python 编译器负责离线编译，Rust 服务端只加载编译后的包：

```bash
PYTHONPATH=src .venv/bin/python tools/export_knowledge_pack.py \
  --excel docs/reference/样例知识源/家具电商售后AI客服规则表.xlsx \
  --excel-out native/csagent-server/tests/fixtures/excel_knowledge_pack.json \
  --builtin-out native/csagent-server/tests/fixtures/builtin_knowledge_pack.json
```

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
| `CS_AGENT_SERVER_ADDR` | `127.0.0.1:8765` | HTTP 监听地址 |
| `CS_AGENT_DB_PATH` | `data/cs_agent.sqlite3` | SQLite 审计库路径 |
| `CS_AGENT_KNOWLEDGE_PACK` | 未设置（空包） | 版本化知识包 JSON 路径 |
| `CS_AGENT_SERVER_WORKERS` | `4` | 有界 HTTP worker 线程数（1–32） |
| `CS_AGENT_LLM_BASE_URL` | 未设置 | OpenAI-compatible 根地址；设置后启用外部 LLM |
| `CS_AGENT_LLM_MODEL` | `default` | 模型名 |
| `CS_AGENT_LLM_API_KEY` | 未设置 | Bearer token；不会写入日志 |
| `CS_AGENT_LLM_TIMEOUT_SECS` | `20` | LLM 请求超时（1–120 秒） |

未配置 LLM 时，单 LLM 节点走本地模板兜底，仍会执行确定性授权、护栏与 SQLite 审计。

## HTTP 接口

### `GET /health`

返回服务状态、知识包版本、已发布知识数量、决策数量与 LLM 是否配置。

### `GET /v1/knowledge`

返回知识包版本与已发布知识摘要列表。

### `POST /v1/decisions`

请求示例：

```json
{
  "tenant_id": "default",
  "shop_id": "391610546",
  "product_ids": [],
  "conversation_id": "conv-1",
  "message": "收到床有小划痕 掉漆了",
  "history": [],
  "facts": [],
  "prior_state": {}
}
```

返回最终动作、草稿、兜底模板、场景/意图、SOP 阶段、金额区间、证据 ID、约束、风险标记、信号、LLM 来源与决策原因；结果会写入 SQLite `decisions` 表。

### `GET /v1/decisions/{decision_id}`

按决策 ID 查询已持久化的决策结果。

## 当前边界

- 已实现核心决策闭环与最小 HTTP API；尚未接入事件采集 ingestion、overlay 推送/WebSocket、知识审批 API、会话协商状态持久化与 SSE 流式输出。
- 当前使用 `tiny_http` + `ureq` + 有界 std worker 线程，避免额外异步运行时内存开销；后续接入 WebSocket/流式时再评估 tokio。
- 当前 API 无鉴权，默认仅绑定 `127.0.0.1`，不要直接暴露公网；部署到内网前需补 token/鉴权与 TLS 终止。
- 策略包当前由已发布知识单元派生；后续可拆为独立版本化 policy pack 文件。
- 不包含本地 embedding 模型或向量库；保持 1C/1GB/<100MB 目标。
