# 剪贴板重定向作为反馈通道：可行性验证

日期：2026-12-14
环境：macOS 27.2.0 (ARM64, T8122) / Omnissa Horizon Client Next 8.17.1 (build 22261165306)
Broker：https://view.z-bank.com:443/broker/xml

## 结论（先说结果）

**GO，作为 optrans 反向反馈通道的 P0 载体可行。**

- 本机 → 远程方向：用户手工验证通过（本机复制任意文本，Horizon 桌面内可粘贴）。这正是反馈通道需要的方向。
- 通道机制：静态证据确认剪贴板重定向插件在跑，且跑在 VChan/MKS 通用双向管道上——与主通道物理分离，不会被 40% 丢帧影响。
- 限制：延迟、最大频率、payload 上限、远程→本机反向，需要远程端探针才能量化；本机侧 TCC 权限（屏幕录制/辅助功能）被系统拒绝，无法 GUI 自动化测端到端时序。

## 证据链

### 1. 启动参数（horizon-protocol PID 11283，当前会话）

```
-s RemoteDisplay.loadClipboardPlugin=TRUE
-s mks.vdp.plugin.name=ngp_client
-s mks.vdp.plugin.args=VChan/2EVDPService/2Elistener,127/2E0/2E0/2E1/3A51109,...
```

- `loadClipboardPlugin=TRUE`：剪贴板重定向插件**明确加载**。
- `ngp_client`：新版 VDP 虚拟显示协议插件。
- `VChan/VDPService/listener,127.0.0.1:51109`：本地 VChan 服务监听地址。

解码：`2E`=`.`，`3A`=`:`。即 VChan/VDPService 在 127.0.0.1:51109 监听。

### 2. 监听端口实测

```
TCP 127.0.0.1:51109 (LISTEN)  horizon-client PID 3981
TCP 127.0.0.1:51110 (LISTEN)  horizon-protocol PID 11283
```

51109 确由 horizon-client 进程持有，与启动参数一致。VChan 通道确实在本机起服务。

### 3. MKSVchan 会话日志

`~/Library/Logs/Omnissa/horizon-MKSVchanClient-0-11283__2026-12-14-09-50.log`：

```
RPCPluginInstance created rcEnabled(TRUE)
Channel.v1.Connect() [OK]
Peer channel object "MKSVchanControlObj" created flags 0xd  → CONNECTED
Peer channel object "MKSVchanDataObj" created flags 0xd     → CONNECTED
```

两个通道对象（Control + Data）均 CONNECTED。注意 `MKSVchanDataObj` —— 这是一个**通用数据通道对象**，印证报告里"VChan 可承载任意双向数据流"的判断。

### 4. 插件二进制

```
Contents/Library/pcoip/vchan_plugins/vdpservice/libmksvchanclient.dylib
Contents/Library/dct/configFiles/Remote_Features/Clipboard.json  (featureName: Clipboard Redirection)
```

### 5. 用户手工端到端验证

本机 `pbcopy` 写入 → Horizon 桌面内粘贴成功。**方向 = 本机 → 远程**，与反馈通道需求一致。

本机剪贴板读写探针稳定（pbcopy/pbpaste 往返一致，`clipboard info` 正常返回 utf8/ut16/string/Unicode 多 flavor）。

## 未能静态验证的部分（需远程端配合）

| 项 | 为何重要 | 如何测 |
| --- | --- | --- |
| 同步延迟 | 决定 REPORT 周期 W 与 ARQ 超时 | 远程端跑一个显示"收到时间戳"的程序，本机写入带时间戳的串，算 RTT |
| 最大频率 | 决定能否每个 W 帧回传一次 | 本机高频连续写剪贴板，远程端计数收到多少条 |
| payload 上限 | 报文字节数（59B 应该远低于上限） | 远程端读取超长串，测截断阈值 |
| 远程 → 本机反向 | DONE(OK) 若想走同通道回传则需要；否则 DONE 可走主通道的 EOT 增强帧 | 远程复制，本机 pbpaste 读 |
| 可靠性/去重 | 剪贴板是状态不是队列，高频写可能丢中间态 | 远程端记录收到的序号序列，查缺口 |

## 对本机侧 TCC 权限的说明

- `screencapture` → "could not create image from display"（屏幕录制权限未授）。
- `osascript` System Events → 权限违例 -10004（辅助功能未授）。
- `ps` → operation not permitted。

这些是 macOS 隐私权限（TCC），不是 WorkBuddy 沙盒。结果：**无法从本机 GUI 自动化操作远程桌面**，因此上述需远程端探针的测试无法由助手独立完成，需用户手工或在远程端执行。

## 对协议设计的影响

1. **载体确定**：P0 反馈载体 = 剪贴板重定向（VChan 上的 MKSVchanDataObj）。协议与载体解耦的设计允许后续换成其他载体。
2. **报文编码**：剪贴板传文本。REPORT/DONE 是二进制结构，需编码为文本（hex 或 base64）经 pbcopy 写入。59B 二进制 → hex 118 字符 / base64 80 字符，远低于剪贴板常规上限。
3. **本机侧写入api**：`pbcopy` 可用（Rust 里可用 `std::process::Command` 调用，或用 clrboard/objc 桥接 NSPasteboard）。
4. **远程侧读取api**：Windows `OpenClipboard`/`GetClipboardData(CF_UNICODETEXT)`，标准 Win32，与 optrans 现有 win32 模块同栈。
5. **共享资源冲突**：剪贴板是全局单例，反馈通道会占用用户剪贴板。P0 阶段可接受（传输期间独占），产品化需考虑冲突规避。
6. **同步延迟未量化** → 协议文档里的 W（REPORT 周期）和 ARQ 超时保持为"实测标定项"不变。

## 建议的下一步验证（需你在远程端操作）

在 Horizon 桌面里打开一个能显示文本的程序（记事本/PowerShell），然后：

1. **延迟**：本机执行 `echo "T$(date +%s%3N)" | pbcopy`，远程粘贴，看时间戳差。
2. **频率/可靠性**：本机循环写 `SEQ-0001`…`SEQ-0100`（每条间隔 200ms），远程端记录收到的序号，统计丢失率。
3. **反向**：远程复制一段文本，本机 `pbpaste` 读，确认 DONE 能否走同通道。

这三项数据回来后，即可把协议的 W、超时、报文长度上限从"标定项"变成确定值。
