# 千牛 WebSocket 接入诊断与下一步方案（已归档）

> 状态：**已归档的诊断记录**（原更新于 2026-11-14，归档于 2026-12-29）  
> 本文只保留当年排查直连 WebSocket 的过程与结论。该路线最终被放弃，相关连接器代码已移除；当前采集路线见[千牛接入系统设计方案](./千牛接入系统设计方案.md)。

## 1. 当时的问题与现象

在有效千牛登录态下，直连适配器已能达到：

```text
capture_status=connected
frames_received=7~11
sync_frames_received=1
payloads_decoded=0
```

但只收到控制/同步帧，没有归一化出真实买家消息。解码后的帧形状是 `/s/vulcan` 的初始同步包（`syncPushPackage` 中 `data.length=0`），不是“加密聊天消息”。

## 2. 已确认的关键事实

1. **入口修正**：千牛登录入口应为 `https://myseller.taobao.com/`，而不是营销门户 `work.taobao.com`；修正后可进入 `QnworkbenchHome`。
2. **直连 WebSocket 能通**：cookie 加载、IM token 获取、WebSocket 握手、`/reg` 注册、收帧与每帧 ACK 均可完成。
3. **初始同步帧不是消息**：`/s/vulcan` 的 `syncPushPackage` 为空，不能把“未解码帧”误判为消息被加密。
4. **页面存在另一条 ACCS 通道**：`ws-msgacs.m.taobao.com`（`serviceId=alsc-applet-msgbox`），与 `wss-cntaobao` 的 IM 协议不同，无法确认承载真实接待消息。
5. **对照实验一致**：在浏览器保持打开、登录态有效的情况下运行开源参考实现 120 秒，同样只收到同步帧、未解出买家消息，排除了本项目解码实现的单方面问题。

## 3. 为什么最终放弃

- 网页侧 WebSocket 只能提供控制面或诊断信息，无法稳定承载真实买家咨询消息；
- 官方 TOP API 需要额外授权且对当前接待会话覆盖不足；
- 本地客户端侧只读采集（进程内存 + `app.log` + `AliRender` 卡片）经真实数据验证可行，成为最终生产路线；
- 继续维护浏览器登录态、cookie/token 与多套 WebSocket 协议适配器，成本高且不可靠。

## 4. 后续验证结论（2026-11-24 至 11-25）

- 千牛 CEF 的 UIA 树不暴露会话列表与消息正文；
- 启动器会吞掉 `--remote-debugging-port`，通过 IFEO/中间进程注入 CDP 调试端口的方案失败并已回滚，当前版本无法外挂 CDP；
- 真实消息以完整 msgpack 记录存在于 `AliWorkbench` 主进程私有堆小区域，collector 将最小扫描区域从 1MB 降到 64KB 后成功采集；
- 焦点由 `app.log` 的 `SetActiveCid` 驱动，日志落盘后 agent 检测与重绘 <50ms，延迟下限来自千牛自身刷盘周期。

## 5. 代码现状

- 本文涉及的 `src/cs_agent/connectors/`（浏览器登录、直连 WS、ACCS 诊断等）已全部移除；
- 当前实现位于 `native/csagent-collector/`（消息/订单/卡片）与 `native/csagent-agent/src/focus/`（焦点）；
- 被否定的路线不再作为备选维护；若未来千牛版本开放调试端口或新通道，再单独评估。
