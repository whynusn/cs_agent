# 千牛（淘宝卖家 IM）接入深入逆向 — 阶段结论

> 更新：2026-11-14。本篇汇总 H5/协议侧全部排查与 Windows 虚拟机抓包结论，并给出后续路线决策依据。

## 1. 核心结论

**买家咨询消息不走任何可用 H5 / 标准 IMPaaS 通道，而是走千牛 PC/手机客户端的私有加密长连接协议（aim.dll 实现）。**

已逐一排除的通道（均以本会话真实登录态验证）：

| 通道 | 结果 |
| --- | --- |
| IMPaaS 直连 wss://wss-cntaobao.dingtalk.com/（主账号） | 连接成功；/reg、getState、ackDiff 正常；/s/para、/s/sync、/s/vulcan 推送均无接待消息 |
| IMPaaS 直连（子账号 达芬奇） | 同上，8 分钟观察 0 条业务推送 |
| /r/Conversation/listNewest（LWP body=[0,20]/[0,50]） | 仅返回归档/通知会话池（16~21 条，最新 2026-11-03，receiver=主账号）；子账号为 0 条 |
| mtop imba 系列（GET_NEW_MSG_IMBA 等） | FAIL_SYS_UNAUTHORIZED_ENTRANCE（邀请制/内部接口，与 ttid 无关） |
| ACCS H5（ws-msgacs.m.taobao.com，H5_4H5XJvZ2kce4N1） | 能连接，0 推送 |
| 开源同类方案调研 | 均为桌面 UI 自动化（无协议接入先例）；官方消息 API 为邀约制且消息脱敏 |

## 2. PC 客户端架构（已解包确认）

- 安装包：AliWorkbench 9.63.20N（宿主机实测当前 9.97.86N）。
- `AliWorkbench.exe`：仅 516KB 启动器。
- `web_chat-packer`：本地 web UI（CEF 渲染）；SDK 方法表仅在 recent/index.js 出现，无 appKey/通道名常量（已混淆）。
- `aim.dll`（7.2MB，无导出、字符串混淆）：IM 核心，实现 IMPaaS(/r/*)、ACCS(accs) 与私有长连接。
- `AliIMX.dll`：薄适配层。
- 阿里系 aux：`AlibabaProtect.exe`（本地 127.0.0.1:60328 监听）。

## 3. 抓包环境（Windows 11 虚拟机，可复用）

- 访问：仅 QEMU hostfwd `127.0.0.1:2222 → guest:22`（slirp NAT，guest=10.0.2.15；直连 guest IP 不可达）。
- 已部署：mitmproxy 12.3.1 便携版（C:mitm），CA 已装入受信任根（certutil -addstore ROOT）。
- 流量接管：mihomo v1.19.34 TUN 模式（C:mihomo，计划任务 SYSTEM 运行），规则可将千牛进程或全量流量导向代理。
- 已验证：千牛全部 HTTP/mtop/打点流量可被 mitm 解密记录（qn_ws.log / qn_flows.mitm）。
- 注意：mitmproxy 的 local 模式（WinDivert）在本机静默失败；系统代理对 aim.dll 原生 socket 无效。

## 4. IM 长连接协议帧（关键样本）

千牛与 IM 网关（203.119.204.x / 59.82.x / 198.18.0.232 fake-ip 等，AS37963）的 443 连接：

- 首字节 0xd1，非 TLS record（0x16）→ **不是 TLS，是私有二进制协议**。
- 帧样本（150 字节）：
  `d1 00 00 96 | 00 00 00 04 | 11 03 | 66 fd 55 c1 21 22 06 80 ...（后随高熵数据）`
- 结构推断：type(1B)=0xd1、length(3B)、seq/type(4B)、ver(2B)=0x1103、payload（加密/混淆）。
- mitmproxy 将其作为裸 TCP 透传（不产生可读消息）；flows 中可见 5 条此类连接。

**含义**：即使完整抓到所有帧，payload 仍为密文；密钥与帧编解码在 aim.dll 内部。

## 5. 下一步路线（二选一）

### 路线 R：逆向 aim.dll（重，周期长）
1. IDA/Ghidra 静态分析 aim.dll；定位 0xd1 帧的编解码与密钥派生（搜索 0x1103 常量、帧头 magic）。
2. Frida 动态 hook：在加解密函数边界取明文（需先定位函数偏移）。
3. 复刻帧协议 + 会话Ticket 接入。预计以周计。

### 路线 U：UI 自动化（稳，开源同类通用做法）
1. Windows 客户机常驻一个"消息监听"脚本（Win32 UIA / CEF DevTools / 图像+OCR 兜底）。
2. 新消息 → 写入本地队列 → cs_agent 后端拉取/回调。
3. 发送侧用窗口自动化模拟（或点击后键入）。
4. 优点：不依赖协议；缺点：依赖虚拟机内客户端存活与界面结构。

## 6. 环境恢复清单（如停止抓包）

- guest：`schtasks /delete /tn mitmreg,mihomotun /f`；结束 mitmdump/mihomo 进程；
- 关闭系统代理（WinINET ProxyEnable=0、`netsh winhttp reset proxy`）；
- 恢复防火墙：`Set-NetFirewallProfile -All -Enabled True`；
- 可选删除 C:mitm、C:mihomo、C:proxifier.exe、C:pkt*.etl/pcapng、C:qn_*.log/mitm。

## 7. 风险评估（R 路线）

| 动作 | 性质 | 风险 |
| --- | --- | --- |
| IDA/Ghidra 静态分析 aim.dll 样本 | 离线文件分析，不接触运行中的千牛 | 无风控风险 |
| 被动抓包（mihomo TUN + mitm / pktmon） | 只读旁路观察，不修改任何请求 | 无风控风险 |
| Frida 注入 hook aim.dll | 进程注入；AlibabaProtect 有反注入/完整性检测 | 触发的更可能是本地崩溃/掉线而非账号风控；建议仅在子账号会话环境操作 |

结论：R 路线可以做到"前 90% 零风控"——静态分析 + 被动抓包都不触碰账号安全；只有最后的动态 hook 环节有本地保护检测风险，且可用子账号隔离。

## 8. aim.dll 初扫记录（2026-11-14）

- 样本：/tmp/qn_unpack/aim.dll，7,249,352 B，PE32+（x86-64），无导出表。
- 帧头 magic 0xd1 未以字面常量出现（运行时构造），字符串层有 ", packet_type="、"[vsock] recv Disconnect Packet" 等协议日志。
- 加密特征：未发现 AES S-box / TEA delta / SHA256 H0 静态常量；存在 MD5 常量与 "Use default/custom encryption hash(key)" 字符串 → key 由 hash 派生，算法可能为魔改/自实现。
- 结论：协议逆向需以动态 hook（在加解密边界取明文）为主，静态辅助。


## 9. 动态注入阶段进展（frida 17.0.1）

- frida 17.26.3 与该 Windows 内部版（29698）不兼容：spawn/attach 均报 Unable to locate the ntdll loader TLS routines；降级 frida==17.0.1 后 spawn/attach 全部可用。
- spawn 后可枚举到 aim.dll 基址（如 0x7ffcfd070000）。Services 会话（SSH）启动的千牛会闪退，必须运行在用户桌面会话（RDP）。
- 主进程（持有 203.119.204.5:443 / 203.119.238.25:443 长连的 AliWorkbench.exe）hook ws2_32!recv/WSARecv 可稳定捕获私有协议帧：上行首字节 0xd1、下行首字节 0xd4，帧头为 1B type + 3B len，payload 高熵加密。抓包确认 IM 服务器 203.119.204.5:443。
- 注意 frida 17 移除了 Module.getExportByName(module, name) 静态方法，需用 Process.getModuleByName(m).getExportByName(fn)；Memory.readByteArray 也移除，用 ptr.readByteArray()。此前 crypto.log/cef.log 为空并非千牛未调用，而是 hook 脚本 JS 报错。
- 本地消息库为加密 SQLite：C:/Users/Public/Documents/AliWorkbench/AliWorkbenchData/IMServiceDir/MessageSDK/3/88bfb62186f873d115ca8fff8b6362cb/channelType0|1/message-0.db（4096B 头 + WAL 276KB），文件头非 SQLite format 3，属 SQLCipher 类加密。
- aim.dll 静态线索：Use default/custom encryption hash(key): 字符串 RVA 0x590c28 / 0x590cb8；lea rip 引用位于 0x49bd76 / 0x49bf10，所属函数起始约 0x49a8a0（加密密钥派生）。
- 当前方案 trace5：hook recv/WSARecv 捕获 d1/d4 帧 → MemoryAccessMonitor 监控帧所在页 → 解密函数读帧时捕获 PC（aim.dll 偏移）→ 对该函数常驻 hook 提取明文。已部署 schtasks qnwatch（每 2 分钟自动尝试挂载）。
- 待办：千牛在用户桌面会话运行后，由心跳或真实消息帧触发 ACCESS 记录，锁定解密函数偏移；再构建只读明文采集器对接 cs_agent。


## 10. 内存明文采集方案（已验证打通）

突破：不再纠缠解密函数，直接周期扫描千牛主进程堆内存中的消息明文标记 PNM（所有 IM 消息块都含 .PNM 前缀），命中即 dump 前后 2.6KB，可完整还原消息。

实测消息块明文结构（买家发 qn-test-2026）：
- 会话：2223047093745.1-2218407736478.1#11001@cntaobao（客服账号-买家账号#会话）
- 消息 ID：mid=4404863193134（.PNM 前 13-16 位数字）
- 元数据 JSON：{paasAppKey, pushMsgType:bc_chat, receiver_nick:cntaobaotb764728668, sender_nick:cntaobaotb940472610424:达芬奇, saasNamespace:taobao}
- 内容：PNM 后的中文/文本段（如 qn-test-2026、好的、好的亲亲、其他商品呢）

采集器 C:/collector3.py（guest，计划任务 qncollect3，frida 17.0.1）：
1. frida.attach(持有 203.119.x:443 的 AliWorkbench PID，当前 8016)；
2. 每 3s Memory.scanSync 全部 rw- 段找 504e4d（PNM），新地址 dump addr-320 起 2600B；
3. Python 正则解析 mid/sid/sender/receiver/content；
4. POST http://10.0.2.2:8765/v1/platform/events（PlatformEvent：event_id=qn-<mid>，platform=taobao，conversation_id=<sid>，message_text=<content>）；
5. 幂等（mid 去重 + cs_agent event_id 主键去重）。

已验证：qn-test-2026 实时入库 cs_agent.sqlite3 platform_events（event_id=qn-4404863193134 等），端到端延迟 <5s。

限制与注意：
- 千牛进程必须存活；AlibabaProtect 会在反复 attach 后杀进程，采集器只 attach 一次、只读内存，实测可长期共存；
- frida 枚举进程在 System/用户会话均看不到千牛（被保护隐藏），必须用 tasklist 先取 PID 再 attach；
- 大于 48MB 的内存段跳过（性能权衡），如漏消息可调大；
- 生产部署：qncollect3 常驻 + 开机自启，千牛重启后需重新取 PID 再拉起采集器。
