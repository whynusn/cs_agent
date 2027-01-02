# 千牛 WebSocket 接入深度分析（已归档）

> 状态：**已归档的历史结论**（原更新于 2026-11-14，归档于 2026-12-29）  
> 本文记录的直连 WebSocket / ACCS H5 / 浏览器路线已被否定，对应适配器与连接器代码已从仓库移除。当前千牛采集路线见[千牛接入系统设计方案](./千牛接入系统设计方案.md)。

## 1. 核心结论

千牛买家的真实咨询消息**不走可稳定复现的 H5 / 标准 IMPaaS / ACCS 通道**，而是由千牛 PC 客户端自己的长连接链路处理。

- `wss-cntaobao.dingtalk.com`：能完成握手、token 注册与初始同步，但只收到控制/同步帧（`/s/vulcan` 的空 `syncPushPackage`），在有效登录态下持续监听也无法解出真实买家消息；开源参考实现 `cv-cat/TaoBaoApis` 在同一登录态下表现一致。
- `ws-msgacs.m.taobao.com`（ACCS H5）：页面创建过连接，但不能确认承载真实接待消息。
- 浏览器工作台页面：入口在 `myseller.taobao.com`，页面网络行为无法提供完整消息流。

因此，任何基于浏览器/网页长连接的方案都无法作为生产路线。

## 2. 最终采用的生产路线

```text
千牛 PC 客户端
  → 本地只读采集（私有内存扫描 + app.log 焦点 + AliRender 订单卡片）
  → 标准事件 v1 → 本地 agent SQLite → T4 上行服务端
  → 会话上下文、知识检索与 Hybrid 决策
  → Overlay push → 原生悬浮窗展示草稿
```

本地采集不依赖页面 DOM、不依赖网页长连接，也不修改千牛客户端；事件以 mid 派生 `event_id`，可幂等重试。

## 3. 代码现状

- 浏览器登录/抓取、直连 WebSocket、ACCS H5、TOP API 适配器已全部移除；
- 当前采集实现见 `native/csagent-collector/` 与 `native/csagent-agent/src/focus/`；
- 旧调研过程见[千牛WebSocket接入诊断与下一步方案](./千牛WebSocket接入诊断与下一步方案.md)；
- 第三方协议参考与许可说明见[第三方来源与复用边界](./third_party/qianniu-adapter-sources.md)。
