# 千牛 WebSocket 接入诊断与下一步方案

更新日期：2026-11-14

> **进展更新**：本文提出的三个分叉点已完成深度分析并落地修复，详见 [千牛WebSocket接入深度分析.md](./千牛WebSocket接入深度分析.md)。
> 根因：直连通道注册后缺少 `getState → ackDiff` 同步握手回显（伪造 ackDiff 使服务端认为客户端已最新，不再下发差量）；
> 叠加 bug：一个 base64 帧内连续打包多个 MessagePack 对象时只解了第一个。
> 已交付：重写后的直连适配器（含拉取兜底轮询）、ACCS H5 诊断适配器、双通道对照探针、16 个新增单测；全量 pytest 与 ruff 通过。

## 1. 当前结论

当前问题已经不是“WebSocket 完全连不上”或“传输层收不到任何帧”。使用有效千牛登录态后，`wss://wss-cntaobao.dingtalk.com/` 可以完成握手、token 注册和初始同步，并能收到服务端帧。

但截至本文记录时，直连通道只收到控制/同步帧，没有归一化出真实买家消息。开源参考实现 `cv-cat/TaoBaoApis` 在同一登录态下也表现出类似行为，因此不能把根因简单归咎于本项目解码代码。

当前更可能的分叉点有三类：

1. 新版千牛 Web 工作台可能通过其它通道或接口推送接待消息，例如 `ws-msgacs.m.taobao.com` 的 ACCS 通道；
2. 直连通道可能仍需要额外订阅、会话状态或“接待中心/未挂起”类业务状态；
3. 当前测试窗口内没有真实买家消息到达，尚不能证明消息通道失效。

## 2. 已确认的关键事实

### 2.1 入口问题

最初打开的 `https://work.taobao.com/` 主要是千牛营销门户，不是登录后的工作台应用。页面脚本中的登录链接指向 `https://myseller.taobao.com/`。

因此已把本项目的千牛浏览器登录入口从 `work.taobao.com` 改为：

```text
https://myseller.taobao.com/
```

该修正后，浏览器能进入 `https://myseller.taobao.com/home.htm/QnworkbenchHome/`。

### 2.2 直连 WebSocket 已能通

在有效登录态下，直连适配器曾经达到以下状态：

```text
capture_status=connected
frames_received=7~11
sync_frames_received=1
payloads_decoded=0
encrypted_frames=1
```

这说明：

- cookie 加载成功；
- IM token 请求成功；
- WebSocket 握手成功；
- `/reg` 注册没有再返回登录态错误；
- 服务端帧能进入接收循环。

### 2.3 初始同步帧不是聊天消息

对未解码帧加入脱敏结构诊断后，看到的帧形状如下：

```text
top_level_keys: body, headers, lwp
lwp: /s/vulcan
body_keys: syncExtensionModel, syncExtraType, syncPushPackage
package_keys: data, endSeq, hasMore, maxHighPts, maxPts, minCreateTime, startSeq, timestamp
data.length: 0
```

因此这一帧只是初始同步状态，不是“加密聊天消息”。`encrypted_frames=1` 这个名字容易误导，后续语义应理解为“syncPushPackage 中没有可解码 payload”，不能直接推断消息被加密。

### 2.4 浏览器页面出现了另一条 WebSocket 通道

浏览器侧探针发现页面创建过以下 WebSocket 主机：

```text
ws.mmstat.com
ws-msgacs.m.taobao.com
```

其中 `ws-msgacs.m.taobao.com` 是公开前端代码中出现的 ACCS H5 通道。页面脚本使用：

```text
appKey: H5_3OMa3Wm2kce4N1
serviceId: alsc-applet-msgbox
token API: mtop.alsc.saas.clogin.accs.getToken
URL: /accs/auth?token=...
```

它和 `wss-cntaobao` 的 IM 协议不同：

| 维度 | wss-cntaobao | ws-msgacs |
| --- | --- | --- |
| 定位 | 淘宝/千牛 IM 长连接 | 通用 ACCS H5 消息通道 |
| 令牌 | `mtop.taobao.login.token.get.h5` | `mtop.alsc.saas.clogin.accs.getToken` |
| 帧语义 | `/reg`、`ackDiff`、`syncPushPackage`、`listUserMessages` | `ACCS_H5`、`DATA`、`ACK`、`HEARTBEAT_ACCS_H5` |
| 数据形态 | JSON 或 base64/MessagePack | base64，可能 gzip，最终业务 JSON |
| 已验证程度 | 已建连，已收到初始同步帧 | 页面创建过连接，但尚未确认真实买家消息走这里 |

## 3. 已进行的尝试

### 3.1 修复系统代理干扰

本机环境存在 `ALL_PROXY`、`HTTP_PROXY`、`HTTPS_PROXY`。直连适配器曾可能受 SOCKS 代理影响。

已做处理：

- `websockets.connect(..., proxy=None)`，除非显式设置 `CS_AGENT_QIANNIU_PROXY`；
- `httpx.AsyncClient(..., trust_env=False, proxy=...)`，避免默认读取系统代理；
- 保留 `CS_AGENT_QIANNIU_PROXY` 作为显式代理配置入口。

### 3.2 增强直连协议实现

对照公开实现后，已在 `src/cs_agent/connectors/qianniu_direct_ws.py` 增强：

- token 请求、签名和过期重试；
- IM WebSocket 注册；
- 每帧 ACK；
- 心跳；
- JSON / Base64 / MessagePack 同步帧解码；
- 文本、图片、卡片消息归一化；
- 真实 `messageId`、`occurredAt`；
- 按 `unb` 用户 ID 和 `_nk_` 昵称过滤卖家自身消息；
- 安全诊断计数。

### 3.3 增加安全诊断

为了避免把 cookie、token、原始消息 payload 写入日志或前端，新增的诊断只保留：

- WebSocket 帧数量；
- `syncPushPackage` 数量；
- 解码 payload 数量；
- 最近帧 `lwp`；
- 未解码帧的键名、类型、长度；
- 浏览器侧 WebSocket 主机和收发计数。

相关字段已经暴露到登录状态接口和前端“连接诊断”区域。

### 3.4 修正登录入口

`src/cs_agent/connectors/login.py` 中的千牛入口已改为 `https://myseller.taobao.com/`，并增加浏览器侧 WebSocket 探针。

### 3.5 实测开源参考方案

为排除本项目实现自身问题，已将开源参考仓库克隆到隔离目录：

```text
/tmp/TaoBaoApis-ref
commit: db37194b5cbdbe98b1722944e71cc04d82a69dcd
```

运行时发现并处理了三个问题：

1. 仓库 `requirements.txt` 不完整，实际还需要 `blackboxprotobuf`、`PyExecJS`、`pydantic`、`typing-extensions`；
2. 参考实现使用旧版 `websockets` 的 `extra_headers` 参数，与本项目当前 `websockets>=14` 不兼容，隔离环境改用 `websockets<14`；
3. `unb`、`_nk_` 属于会话 cookie，浏览器关闭后不会留在 persistent profile 中，因此不能先关闭浏览器再导出 cookie，必须保持浏览器会话打开。

最终在浏览器保持打开、登录态有效的情况下运行参考方案 120 秒，结果：

```text
handle_calls=13
sync_items=1
decoded_logs=0
own_logs=0
```

这与本项目直连适配器的表现一致：能建连、能收帧，但没有解出买家聊天消息。

## 4. 验证状态

本文记录前，本项目相关改动已通过：

```bash
uv run ruff check src/cs_agent/connectors/login.py src/cs_agent/connectors/qianniu_direct_ws.py src/cs_agent/schemas.py tests/test_login_ws_probe.py tests/test_qianniu_connector.py
uv run pytest -q
cd frontend && bun run build
```

结果：

```text
25 passed
frontend build success
```

## 5. 下一步方案

### 5.1 第一优先级：用真实买家消息做双通道对照

只靠控制帧无法判断消息通道是否失效。下一步应保持千牛登录态，让买家账号发送一条测试消息，同时观察：

- `wss-cntaobao` 是否出现新的非空 `syncPushPackage`；
- `ws-msgacs` 是否出现 `serviceId=alsc-applet-msgbox` 的 `DATA`；
- 页面是否通过其它 HTTP/2 或轮询接口更新会话列表；
- 本地直连适配器是否产生 `platform.event.normalized`。

建议按以下标准判断：

| 现象 | 结论 |
| --- | --- |
| `wss-cntaobao` 出现非空聊天 payload | 当前直连方案仍有戏，重点修解码或过滤 |
| `ws-msgacs` 出现消息 `DATA`，但 `wss-cntaobao` 没有 | 新版页面改用 ACCS 推送，需要实现 ACCS 适配器 |
| 两个 WebSocket 都无消息，但页面 UI 收到消息 | 消息可能通过 HTTP/2、SSE、轮询或其它内部接口，需要抓页面网络请求 |
| 买家消息确实发出，页面 UI 也没有显示 | 可能是账号权限、分流、挂起状态或平台侧路由问题 |

### 5.2 第二优先级：实现 ACCS 诊断适配器

如果双通道对照显示 `ws-msgacs` 收到真实消息，应新增独立探针或适配器，而不是继续把 ACCS 塞进现有 `syncPushPackage` 解码器。

需要实现：

1. 调用 `mtop.alsc.saas.clogin.accs.getToken`；
2. 连接 `wss://ws-msgacs.m.taobao.com/accs/auth?token=...`；
3. 处理 `ACCS_H5` 的 `DATA`、`ACK` 和 `HEARTBEAT_ACCS_H5`；
4. 解 base64，必要时解 gzip；
5. 解析业务 JSON；
6. 按 `serviceId=alsc-applet-msgbox`、`source`、`busi` 判断是否为千牛接待消息；
7. 归一化到现有 `PlatformEvent`。

### 5.3 第三优先级：浏览器网络级对照

如果 ACCS 也不是消息通道，应在页面真实收到消息时记录脱敏网络请求：

- 请求 URL 主机和路径；
- HTTP 方法；
- 响应状态；
- 响应体键名和类型；
- 是否包含会话/消息数组。

同样不记录 cookie、token、完整 URL 查询参数和原始业务 payload。

### 5.4 兜底方案

如果自研 WebSocket 链路始终无法稳定收到接待消息，应转向更稳的路径：

1. 淘宝开放平台官方消息/API；
2. 千牛客户端侧自动化，但需评估稳定性和合规边界；
3. 将消息接入范围先收缩到官方 API 已支持的 topic 和事件。

## 6. 当前代码位置

- 直连适配器：`src/cs_agent/connectors/qianniu_direct_ws.py`
- 登录入口与浏览器探针：`src/cs_agent/connectors/login.py`
- 状态模型：`src/cs_agent/schemas.py`
- 前端状态类型：`frontend/src/types.ts`
- 前端诊断展示：`frontend/src/main.ts`
- 浏览器探针测试：`tests/test_login_ws_probe.py`
- 直连协议测试：`tests/test_qianniu_connector.py`
- 第三方来源与复用边界：`docs/third_party/qianniu-adapter-sources.md`

## 7. 风险与注意事项

1. 不要把 `/s/vulcan` 的空 `syncPushPackage` 误判为“收到买家消息但内容还原失败”。
2. 不要根据一次 120 秒监听没有消息就断定平台砍掉接待能力；必须确认窗口内确实有买家消息发出。
3. `ws-msgacs` 是通用 ACCS 通道，不能假设它一定承载完整聊天内容；它可能只是通知触发器，消息内容仍需另行拉取。
4. 浏览器侧 WebSocket 探针的 `frames_received=0` 尚不能完全证明页面没有收到帧，可能受页面上下文、worker 或事件绑定范围影响；需要结合页面 UI 和网络请求确认。
5. 继续坚持日志脱敏：不记录 cookie、token、完整带凭证 URL、买家消息原文和附件内容。
