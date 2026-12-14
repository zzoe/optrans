# optrans — Optical Transfer

基于 QR-like 视觉编码的高速文件传输工具。发送端将文件编码为全屏灰度帧，接收端截屏解码还原文件。

## 快速开始

```powershell
# win7构建
cargo +nightly build --release --target x86_64-win7-windows-msvc -Z build-std

# win8+构建
cargo build -r

# 发送文件
optrans send ./file.bin

# 接收文件（输出路径可选）
optrans receive [./output.bin]

# 带外反馈（闭环 ARQ）：两端都加 --feedback
# 发送端在 Horizon 远程 VM 内运行，接收端在本机：
optrans send ./file.bin --feedback
optrans receive --feedback
```

## 命令行参数

| 子命令    | 参数       | 说明                                             |
| --------- | ---------- | ------------------------------------------------ |
| `send`    | `path`     | 待发送的文件路径                                 |
| `send`    | `--frame-interval-ms` | 每帧驻留毫秒，默认 200（实测拐点）。启用反馈后会在此基础上自动下探 |
| `send`    | `--feedback` | 启用带外反馈：速率闭环（按 quality 调帧间隔）+ 按缺失块位图 ARQ 重传数据块（仅 Windows） |
| `send`    | `--fec-parity` | 每组实际发送的校验分片数（≤64）。反馈模式默认 16，盲发默认 64 |
| `send`    | `--feedback-timeout-ms` | EOT 后 ARQ 等待窗口超时，默认 30000 |
| `receive` | `[output]` | 输出文件路径（可选，不指定时从发送端元数据解析） |
| `receive` | `--feedback` | 启用带外反馈：把缺口位图/链路质量/结果写入剪贴板（Windows/macOS） |
| `receive` | `--feedback-interval` | 每 N 个新帧上报一次缺口，默认 8 |
| `receive` | `--feedback-timeout-ms` | EOT 后等待重传至完整的超时，默认 30000 |

反馈通道默认关闭（保持纯光学单向行为）。启用时占用系统剪贴板，两端需同时开启。详见 `docs/FEEDBACK_PROTOCOL.md` 与 `docs/CLIPBOARD_CHANNEL_VERIFICATION.md`。

## 节拍与吞吐

发送端按**固定节拍**排帧：等待时间 = 间隔 − 本帧已耗时（绘制 + DwmFlush 约 40ms），
保证长期帧率严格等于 `1/间隔`。窗口只重绘帧图案区域，边距首帧刷黑后不再重绘，
避免每帧整窗 10.9MB 的填充与贴图。

20MB / 415 块实测（3420×2224 远程桌面，8 级灰度）：

| 版本 | 帧数 | 实测耗时 | 吞吐 |
| --- | --- | --- | --- |
| beta.2（200ms + 全量 parity） | 671 | 161 s | 130 KB/s |
| beta.3（节拍修正 + parity 16） | 479 | 目标 ≈ 96 s | ≈ 219 KB/s |

接收端按测得帧周期对「同帧重复截图」节流，把 3.7× 过采样降到约 2×。

## 日志

每次运行在**当前目录覆盖写** `optrans.log`，每行以本地时间戳开头，格式：

```
2026-12-14 11:42:03.275 INFO  receiver::engine > 收到 EOT 信号（采集端），停止接收新数据帧
```

控制台同步输出同一格式。级别默认 `Info`，用环境变量提升：

```powershell
$env:OPTRANS_LOG="debug"; .\optrans.exe receive --feedback   # 含每帧/每次 REPORT 详情
```

逐行 flush，进程被强杀时日志停在最后一行，可直接定位卡点。

所有调优参数均为程序内部常量，可在 `src/common/constants.rs` 中调整。

## 架构

```
┌──────────────────────────────────────────────────────────────┐
│                         Sender                               │
│  file → read_file → FEC encode → Frame build → render → win  │
│                           │                                  │
│                           ▼                                  │
│                    渲染线程(异步)                            │
│                    channel(容量2)                            │
│                           │                                  │
│                           ▼                                  │
│                    显示循环(串行)                            │
│                    每帧 interval_ms                          │
└──────────────────────────────────────────────────────────────┘
                              │
                         屏幕光学通路
                              │
┌──────────────────────────────────────────────────────────────┐
│                         Receiver                             │
│                                                              │
│  capture线程 ──tx──→ aggregator线程                          │
│      │ spawn               │                                 │
│      └→ decode线程         │                                 │
│          做完 drop tx      │                                 │
│                            │                                 │
│  FrameCollector            │                                 │
│   seen_seqs去重            │                                 │
│   block→buffer             │                                 │
│   EOT→flush→写文件         │                                 │
└──────────────────────────────────────────────────────────────┘
```

### 发送端流程

1. **文件读取与分块**：`read_file_with_block_size()` 读取文件、计算 SHA-256、按帧容量分块
2. **块级 FEC 编码**：每组 128 个数据块 + 64 个校验块（容错 33%）
3. **帧构建**：组装元数据帧、数据帧（支持多块合并）、FEC 校验帧、EOT 帧
4. **灰度渲染**：将帧渲染为 RGBA 像素缓冲区（含 Finder Pattern、格式信息、数据矩阵）
5. **异步渲染 + 串行显示**：渲染线程通过有界 channel 发送像素，显示循环严格串行输出

### 接收端流程

1. **截屏捕获**：全速全屏截屏
2. **帧定位**：通过三个 Finder Pattern 定位帧角，支持长方形帧
3. **格式信息解码**：快速提取帧类型、序号、块索引等信息做去重预判
4. **并行解码**：新帧 spawn decode 线程处理 payload
5. **聚合重组**：aggregator 线程去重排序、FEC 恢复、SHA-256 校验、写文件

## 帧格式

```
┌────────────────────────────┐
│  Finder Patterns (3×7×7)   │
│  TL ──────────────── TR    │
│  │                         │
│  Format Info (顶2行)       │  ← CRC16 + 多数投票
│  │                         │
│  Data Modules              │  ← RS(255,217) + 灰度编码
│  │                         │
│  BL                        │
└────────────────────────────┘
```

### 帧类型（FrameType）

| 类型        | 值  | 说明                                              |
| ----------- | --- | ------------------------------------------------- |
| `Meta`      | 0   | 元数据帧：文件名、大小、SHA-256、总块数、FEC 参数 |
| `Data`      | 1   | 数据帧：文件数据块（支持多块合并）                |
| `EOT`       | 2   | 传输结束帧：空载荷，表示发送完成                  |
| `FecParity` | 3   | FEC 校验帧：块级 RS 纠删码的校验分片              |

### 格式信息（FormatInfo）

104 bits（13 bytes），含 CRC16 后共 15 bytes：

| 字段                | 位数 | 说明                                                                    |
| ------------------- | ---- | ----------------------------------------------------------------------- |
| `frame_type`        | 2    | 帧类型                                                                  |
| `frame_sequence`    | 16   | 帧序号，从 0 递增，用于去重                                             |
| `block_index`       | 32   | 数据块索引（FecParity 帧：高 16 位 = group_idx，低 16 位 = parity_idx） |
| `total_blocks`      | 32   | 总数据块数（仅元数据帧有效）                                            |
| `payload_bytes`     | 21   | 载荷字节数（最大 2,097,151）                                            |
| `encoding_mode_bit` | 1    | 编码模式：0=二值，1=灰度                                                |

### 元数据帧载荷格式

| 字段             | 长度 | 说明                     |
| ---------------- | ---- | ------------------------ |
| `name_len`       | 1B   | 文件名长度               |
| `file_name`      | N B  | 文件名（UTF-8）          |
| `file_size`      | 8B   | 文件大小（LE）           |
| `sha256`         | 32B  | 文件哈希值               |
| `total_blocks`   | 4B   | 总数据块数（LE）         |
| `fec_k`          | 2B   | FEC 每组数据分片数（LE） |
| `fec_m`          | 2B   | FEC 每组校验分片数（LE） |
| `fec_groups`     | 4B   | FEC 组数（LE）           |
| `fec_shard_size` | 4B   | FEC 分片字节长度（LE）   |

### 数据帧载荷格式（多块合并）

| 字段             | 长度   | 说明           |
| ---------------- | ------ | -------------- |
| `count`          | 2B     | 块数量（LE）   |
| `block_index[N]` | 4B × N | 块索引（LE）   |
| `data_len[N]`    | 4B × N | 数据长度（LE） |
| `data[N]`        | 变长   | 块数据         |

## 技术特性

### RS(255,217) 帧内纠错

- 每帧数据经过 RS(255,217) 编码
- 217 个数据码字 + 38 个校验码字
- 可纠正单帧内最多 19 个字节错误（捕获噪声）

### 块级 FEC（前向纠错）

- RS(192,128) 纠删码：每组 128 个数据分片 + 64 个校验分片
- 容错率 33%，接收端收到任意 128 个分片即可恢复该组全部数据
- 应对远程桌面（Horizon/Citrix）协议层丢帧

### 灰度编码

| 灰度级数 | Bits/Module | 说明                        |
| -------- | ----------- | --------------------------- |
| 2        | 1           | 二值模式（黑/白）           |
| 4        | 2           | 4 级灰度                    |
| 8        | 3           | 8 级灰度                    |
| 16       | 4           | 16 级灰度（默认，最高密度） |

灰度值采用等间距分布，解码阈值为相邻灰度值的中点。

### 心跳机制

帧右下角注入 2×2 像素的心跳块，帧序号决定灰度值循环（基准 128 ± 1），用于接收端同步检测。

### 带外反馈通道（可选，闭环 ARQ）

默认纯光学单向。两端启用 `--feedback` 后，借用 Horizon 剪贴板重定向
（MKS VChan 上的 Clipboard 插件）建立一条极窄反向通道：

- **接收端**每 N 帧把各 FEC 组缺口（组号 + 还差几个分片，约几十字节）编码成
  base64 文本写入剪贴板；数据完整后写 `DONE(OK)`。
- **发送端**独立线程读剪贴板、更新共享缺口快照（状态语义：重复/乱序/丢失都无害，
  只取最新 seq）；EOT 驻留后进入 DONE_WAIT，按快照用常驻 parity 分片渲染重传帧，
  收到 DONE 或超时收口。

反馈只说"哪里缺"，补的数据仍走高带宽光学主通道，故反向只需几百 bps。
反馈通道不可用时自动退回纯 FEC 盲发。报文格式、状态机与理论依据见
`docs/FEEDBACK_PROTOCOL.md`；剪贴板通道可行性证据见 `docs/CLIPBOARD_CHANNEL_VERIFICATION.md`。

## 常量配置

主要常量位于 `src/common/constants.rs`：

| 常量                       | 默认值 | 说明                           |
| -------------------------- | ------ | ------------------------------ |
| `MODULE_PIXELS_DEFAULT`    | 4      | 每模块像素数（2-8，偶数）      |
| `MODULES_PER_SIDE_DEFAULT` | 200    | 默认每边模块数                 |
| `FRAME_INTERVAL_MS`        | 100    | 帧间隔毫秒                     |
| `GRAY_LEVELS_DEFAULT`      | 16     | 灰度级数                       |
| `FRAME_MARGIN_PX_DEFAULT`  | 20     | 帧边距像素（远程桌面建议 120） |
| `FEC_DATA_SHARDS`          | 128    | FEC 每组数据分片数             |
| `FEC_PARITY_SHARDS`        | 64     | FEC 每组校验分片数             |

## 技术栈

- Rust（纯 std，无异步运行时）
- RS(255,217) 纠错码（reed-solomon crate）
- Win32 GDI 全屏窗口 / 截屏
- 多线程流水线架构
- SHA-256 文件完整性校验
- CRC-16/XMODEM 格式信息校验

## 许可证

MIT
