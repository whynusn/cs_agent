# 千牛适配器第三方来源与复用边界

更新日期：2026-11-14

## 结论

当前千牛直连适配器不是凭空手写的私有协议猜测，而是按公开开源实现逐文件、逐行为核对后移植到本项目 Python 运行时。已对齐的部分包括：

- 淘宝 H5 token 接口、`_m_h5_tk` cookie、时间戳和签名重试；
- 千牛 IM WebSocket 地址、连接头、`/reg` 注册帧和设备标识；
- `/r/SyncStatus/ackDiff` ACK、`/!` 心跳和每帧确认；
- JSON 以及 Base64/MessagePack 同步消息解码；
- 买家消息抽取、去重和统一 `PlatformEvent` 归一化；
- 浏览器登录成功后的自动连接、失败退避重试和安全错误状态。

## 为什么没有直接复制 TaoBaoApis 的 Python 文件

`cv-cat/TaoBaoApis` 的代码是非常有价值的协议参考，但在本次核对时仓库没有发现明确的 `LICENSE` 文件。没有许可证时，不能把其文件原样拷入本项目并重新分发；否则会把“参考源码”误变成“可再发布的第三方代码”。因此，本项目只吸收其可验证的协议行为，不复制其 Python 文件，也不复制其未声明许可的代码片段。

## 可合法复用的来源

`cv-cat/catbus` 已声明 MIT 许可证，且其淘宝 Web 适配器把实现拆成了清晰的文件边界。本次对照固定在 commit `1c146569db6a4e6c2ed25bdf7bc412633e2b3908`，并将等价逻辑实现到 `src/cs_agent/connectors/qianniu_direct_ws.py`：

- `src/platforms/_shared/impaas.ts`（blob `65cb2f42426d648cf9d5e392e1c4ef0bd163258a`）：注册、ACK、心跳、同步帧生命周期；
- `src/platforms/taobao/web/profile.ts`（blob `deeffabf16504da9cf3403fb47a451bd66384068`）：淘宝/千牛请求头和 IM 常量；
- `src/platforms/taobao/web/api.ts`（blob `e5282ed9eb69fc43cd808d25b5beb8df324c2eb2`）：token 获取、签名和过期重试；
- `src/platforms/taobao/web/sign.ts`（blob `5129e561f4f09c34a72c86bcd2e89abb7632a6dc`）：`mid`、设备标识、MessagePack 解码入口；
- `src/platforms/taobao/web/im.ts`（blob `a9ee2c5a6cc7cd9eb98557044eed9514e86a7d1f`）：WebSocket 帧结构和 IMPaaS 通信流程；
- `tests/taobao.test.ts`：连接、认证过期和协议形状的回归思路。

这不是把 TypeScript 文件机械塞进 Python 服务：`catbus` 的文件依赖其自身运行时和模块图，直接复制到本项目不会自动成为可运行的适配器。当前实现保留本项目已有的连接器、存储和事件管线，同时按上述文件的边界做了等价移植；这样后续可以把每个协议差异单独对照和回归。

## 后续若要真正 vendor 文件级实现

如果后续希望完全采用文件级复用，应只从已确认许可证的来源中选择，并同时带上：

1. 对应版本的原始文件；
2. 原始许可证和版权声明；
3. 固定 commit 或发布版本；
4. 本项目与原始运行时之间的适配层；
5. 针对 token、注册、ACK、心跳和消息解码的 golden tests。

在当前 Python/FastAPI 架构下，直接 vendor 整套 TypeScript `catbus` 会引入 Node 运行时和另一套状态管理，反而不能解决消息接入问题。当前的逐文件行为移植已经覆盖其关键协议路径；如果后续出现具体协议差异，应优先补充对应源文件的对照测试，而不是继续猜参数。

## 运行时边界

直连 WebSocket 仅负责只读消息接入。它仍然需要用户在本服务打开的持久化浏览器上下文中完成千牛登录，以便取得有效的 Taobao IM cookie；登录成功后由后台任务自动尝试连接，不需要再手动点击“开始监听”。如果 token 接口返回 `FAIL_SYS_SESSION_EXPIRED` 或相近错误，前端会显示“等待千牛登录态”，后台按退避策略重试。

