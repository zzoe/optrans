# optrans 带外反馈协议设计 (v0.1)

> 背景：基于对 VMware Horizon View Client 的静态分析报告结论——厂商自己就把
> "画面下行"与"控制上行"分通道走，并留有通用低带宽双向管道 (VChan)。
> 本协议把 optrans 从"发送端盲发 + 固定 33% FEC"升级为闭环 Hybrid ARQ。

## 1. 目标与边界

**目标**：在远程桌面实测 ~40% 丢帧下，用极窄反向通道回传缺口，提高传输成功率与有效吞吐。

**边界**：

- 只定义协议与接入点，不含代码实现。
- 反馈通道与物理载体解耦：假设存在一条能承载几十~几百字节、允许数百 ms~数 s 延迟、可能丢包的双向低带宽通道。载体（UDP / 串口 / 声波 FSK / 第二光通道 / Horizon 剪贴板虚拟通道）属适配层。
- 不改变现有光学主通道的帧格式与去重语义（块级 first-write-wins）。

## 2. 带宽预算：为什么必须是组级反馈

以代码实测值为基准（`fec.rs` 注释中的 50549 B、README 的 200×200 modules / 16 级灰度）：

| 量 | 值 | 来源 |
| --- | --- | --- |
| 单帧 payload | 50549 B | `fec.rs:182` 短分片注释 |
| `block_size` | 50539 B | `transmit.rs:135`（payload − 10） |
| 359 MB 文件块数 | ~7450 | 359×1024² / 50539 |
| FEC 组数（k=128） | ~59 | `fec_group_count(7450)` |
| 数据帧 + 校验帧 | ~7450 + 3776 ≈ 11226 | 1 块/帧 + 59×64 parity |

三种反馈粒度对比：

| 粒度 | 大小 | 300 bps 耗时 |
| --- | --- | --- |
| 逐帧 ACK bitmap | 11226/8 ≈ 1403 B | ~37 s |
| 逐块 ACK bitmap | 7450/8 ≈ 931 B | ~25 s |
| **组级 deficit（本协议）** | **59 B** | **~1.6 s** |

结论：全量 bitmap 直接排除，组级 deficit 是几百 bps 下唯一实用的粒度。

**理论依据（充分统计量）**：接收端只需让发送端知道"每组还差几个分片"，而非每个帧的成败。组级 deficit 是 FEC 恢复判定（已收分片数 ≥ k）的充分统计量——知道它就能决策重传，知道更多（逐帧）并不改善决策。这是信息论意义上的最小充分反馈。

## 3. 协议分层

```
┌──────────────────────────────────────────┐
│ 应用层   DONE（文件完整性确认）            │
├──────────────────────────────────────────┤
│ ARQ 层   REPORT（组级 deficit + CQI）      │
│          REQUEST（可选：精确帧 NACK）      │
│          重传调度（增量冗余）              │
├──────────────────────────────────────────┤
│ 会话层   HELLO / session_id / msg_seq      │
│          CRC16 + 重发去抖                  │
├──────────────────────────────────────────┤
│ 载体层   UDP / 串口 / FSK 声波 / 光 / 剪贴板 │
└──────────────────────────────────────────┘
```

## 4. 报文格式

通用头（5 B）：

| offset | size | field | 说明 |
| --- | --- | --- | --- |
| 0 | 2 | magic | `0x4F54` ("OT") |
| 2 | 1 | type | 0x01..0x05 |
| 3 | 1 | msg_seq | 滚动序号，抗重放/去重 |
| 4 | 1 | flags | bit0=need_ack，余保留 |

尾部：CRC16/XMODEM（2 B, LE），覆盖 header+payload。复用 `common::crc`。

**0x01 REPORT**（接收端 → 发送端，核心，约 59 B）：

| field | size | 说明 |
| --- | --- | --- |
| session_id | 4 B | `meta.sha256` 前 4 字节 |
| report_seq | 2 B | 报告序号，LE |
| window_ok | 2 B | 本窗口成功解码帧数 |
| window_total | 2 B | 本窗口应收帧数 |
| quality | 1 B | 0-100，= ok/total（即 CQI） |
| groups_len | 1 B | 后续 deficit 条目数 |
| deficits | groups_len × 3 B | `group_idx`(u16 LE) + `deficit`(u8) |

`deficit = max(0, k − (该组已收数据分片 + 已收校验分片))`；0 不列入 groups。

**0x02 REQUEST**（可选，精确帧 NACK）：`session_id`(4) + `count`(1) + `frame_seq`[count×2, LE]。

**0x03 DONE**（接收端 → 发送端）：`session_id`(4) + `result`(1: 0=OK/SHA256 通过, 1=FAIL)。

**0x04 HELLO**（握手）：`version`(1) + `caps`(2 bitmask: bit0=REQUEST, bit1=RATE) + `max_bps`(2, LE) + `rtt_ms`(2, LE)。

**0x05 RATE**（发送端 → 接收端，可选）：`epoch`(1) + `interval_ms`(2, LE)。

## 5. ARQ 策略：组级 Selective Repeat + 增量冗余

采用 **Hybrid ARQ Type-II（增量冗余）** 思想，而非重传原始数据：

1. 接收端在 COLLECTING 阶段周期性（每 W 帧）发 REPORT，列出 `deficit>0` 的组。
2. 发送端收到 REPORT：对每个缺口组，从常驻内存的 `ParityShards.groups[g]` 取 parity 分片，重发 `deficit + margin` 个（margin 1~2，抗反馈滞后）。
   - **为什么发 parity 而不是数据块**：parity 已在内存（`build_parity_shards_streaming` 结果常驻），重发零文件 IO；数据块需二次读文件。且 parity 是"增量冗余"——已收分片 + 新 parity 即可解码，重复 parity 被 `(group, parity_idx)` 去重忽略，天然幂等。
   - 重传帧复用 `Frame::new_parity`，seq 继续全局递增（u16 回绕安全，因去重是块级）。
3. 接收端 FEC 恢复后重算 deficit；全 0 且 SHA-256 通过 → 发 `DONE(OK)`。
4. 发送端收到 `DONE(OK)` 才关窗口——把当前"EOT 盲驻留 1.5s"变成真正的握手确认。

**可靠性**：REPORT 本身可能丢/坏。发送端 EOT 后进入 DONE-WAIT，等待接收端周期 REPORT 重发，直到 DONE 或超时上限；`msg_seq + CRC` 防重复计入。

**理论依据**：Selective Repeat 只重传真正缺失的组，比 Go-Back-N 省带宽；HARQ Type-II 重传校验片而非原数据，接收端合并多次冗余共同解码，相同发送量下纠错能力强于 Type-I。均为 3GPP/802.11 标准实践。

### 5.1 并发模型：状态快照，不是命令队列（关键设计决策）

反馈线程与发送流水线**并行**，但反馈**不直接 push 重传任务进发送队列**——而是覆盖写一个共享缺口快照，发送循环在检查点主动读取。原因：

- 若用 FIFO 命令队列：同一组会被多条 REPORT 重复入队（浪费带宽），且丢一条 REPORT 就漏一次重传（加深实时性依赖）——与设计目标相反。
- 用状态快照：REPORT 是"当前还缺哪些组"的**全量状态**而非"请重传第 N 组"的命令。重复 / 乱序 / 晚到 / 丢失都无害，只取最新一份。这才真正把反馈从同步依赖解耦成异步信号。

数据结构：`Arc<Mutex<FeedbackState>>`，`FeedbackState { report_seq, deficits: HashMap<group_idx, deficit>, quality, done }`。

- **反馈线程**（新增）：独立阻塞在载体 recv（剪贴板轮询 / socket），解析 REPORT → CRC 校验 → 校验 `report_seq` 单调（丢弃过时快照）→ 覆盖写快照。不碰渲染/显示。
- **渲染线程**（现有）：读快照决定重发哪些 parity 组；parity 常驻内存，零 IO。
- **display loop**（现有）：串行显示的检查点（发完 parity 进入 DONE_WAIT 后每轮）读快照。

**为什么契合剪贴板**：剪贴板是全局单例、写入覆盖的状态通道，天然只适合状态语义；塞命令队列会丢中间态。**降低实时性依赖**正是这个转换——反馈延迟不再等于吞吐损失，反馈丢失不再不可恢复。

**过时快照防护**：每条 REPORT 带 `report_seq`；快照只接受严格大于当前 seq 的更新。接收端 deficit 只会随恢复单调下降，因此旧 seq 的缺口更大，若误用会导致重传已恢复的组。

### 5.2 检查点策略

重传帧不插入正常帧序列中间（避免打乱 seq 顺序、干扰接收端缺口判定），而是集中在两个检查点：
- **EOT 之前**：若此时快照已有缺口，先重传一轮再发 EOT。
- **DONE_WAIT 期间**（原 EOT 驻留窗口）：每轮读快照，有缺口则重传，直到快照清空（全组 deficit=0）或收到 DONE / 超时上限。

这样反馈不需要"恰好在某一帧到达"——只要在 DONE_WAIT 窗口结束前抵达即可，窗口时长即反馈的实时性预算。

## 6. 链路自适应（Link Adaptation）

`REPORT.quality` 即 CQI，类比无线系统 CQI→MCS 映射：

| quality | 发送端动作 | 接收端需知晓？ |
| --- | --- | --- |
| < 50 | `interval_ms ×2`，重传轮数上限提高 | 否 |
| 50–80 | 维持，deficit 驱动按需重传 | 否 |
| > 95 | `interval_ms` 回落，减少冗余重传 | 否 |

**关键约束**：不中途改 `gray_levels` / `module_pixels` / `fec_m`。

- `FormatInfo` 仅 1 bit `encoding_mode_bit`，接收端无法区分 8/16 级灰度，改 levels 会用错阈值。
- `fec_k/fec_m` 固化在 meta 帧，改了要重发 meta 并重置所有组状态。
- 保守方案：自适应只调"时间维度"（帧间隔、重传轮数），不动"编码维度"。若要支持编码自适应，需扩展 `FormatInfo` 加 `gray_levels` 字段——列为后续演进。

**理论依据**：只调接收端无需重新同步的参数，可避免控制面开销；时间分集（拉长帧驻留）是抵抗突发丢帧最直接的手段，不需改编码参数。

## 7. 状态机

发送端：

```
IDLE → SENDING → DONE_WAIT → [REPORT] → RETRANSMIT → SENDING
                     │                                  │
                     ├─ [DONE OK] → CLOSE ← [DONE FAIL] ┘
                     └─ [timeout] → CLOSE（降级：接受只靠 FEC 的结果）
```

接收端：

```
WAIT_META → COLLECTING ⇄ [周期 REPORT] → VERIFY → [DONE OK/FAIL]
                  └─ [FEC 不可恢复] → REQUEST → COLLECTING
```

**降级路径**：反馈通道不可用时自动退化为当前纯 FEC 盲发，行为与今天完全一致。闭环是增强，不是依赖——这是硬约束。

## 8. 与现有代码的对接点

| 文件 | 改动 |
| --- | --- |
| `common/types.rs` | 新增 `FeedbackMsg` / `FeedbackType` / `DeficitEntry` |
| `common/crc.rs` | 复用现有 CRC16（无需改） |
| `common/feedback.rs` | 新建：报文编解码、session_id 提取、校验 |
| `receiver/collect.rs` | 新增 `group_deficits()`：复用 `try_fec_recover` 的分片计数逻辑算每组缺口 |
| `receiver/engine.rs` | aggregator 每 W 帧发 REPORT；SHA-256 通过后发 DONE |
| `sender/transmit.rs` | EOT 后进入 DONE_WAIT 循环；按 REPORT 重发 parity；收到 DONE 才关窗 |
| `platform/win32/*` | 载体适配（UDP / 命名管道 / 剪贴板）的 send/recv trait |

**现成可复用**：`ParityShards` 常驻内存 → 重发零 IO；块级 first-write-wins → 重传帧天然幂等；CRC16 模块 → 反馈校验现成。

## 9. 理论依据汇总

| 设计 | 依据 |
| --- | --- |
| 组级 deficit 反馈 | 充分统计量：FEC 恢复只需"已收分片数 ≥ k" |
| NACK-only | Selective Repeat，低错误率下效率远高于 ACK 全量 |
| 重 parity 而非数据 | HARQ Type-II 增量冗余 + 零 IO + 幂等 |
| quality → 间隔 | 链路自适应 CQI/MCS + 时间分集 |
| 反馈 CRC + seq | 反馈信道不可靠，同主通道需校验 |
| 降级到纯 FEC | 闭环是增强非依赖，保证可用性下限 |

## 10. 分阶段落地

- **P0 最小闭环**：REPORT + DONE + 组级 parity 重传，把"盲发"变成"确认发"，不改编码参数。
- **P1**：自适应（quality→interval）、REQUEST 精确帧 NACK。
- **P2**：载体适配（剪贴板虚拟通道 / 声波 / 串口）、HELLO 能力协商。
- **P3**：扩展 `FormatInfo` 支持编码参数自适应。

## 11. 未决问题

- 反馈载体由实际物理隔离程度决定；协议与载体解耦，不影响 P0。
- W（REPORT 周期，单位帧）与 margin 需按实测 RTT/丢帧标定——不拍脑袋，P0 后做对照实验（开环 vs 闭环有效吞吐）。
- `msg_seq` 8 bit 在高反馈频率下会回绕，靠 CRC + session_id 联合去重，需压测。
- 359MB / 40% 丢帧的端到端收益无实测基线，建议 P0 后量化。

---

## 8. v2 设计调整（实测后，2026-12-14）

第一轮实测暴露问题：415 块只收到 93 块（78% 丢帧），且反馈闭环零重传。日志与
代码定位出三层原因，据此把设计从「FEC 盲发 + 尾部 parity 补」调整为「速率闭环 +
数据块 ARQ + FEC 兜底」。

### 8.1 根因
- **结构性丢帧**：发送端 100ms/帧刷屏，远程桌面视频管线只能完整呈现约 2~3fps，
  中间帧被合并丢弃（seq 成段跳空 84/66/40 帧）。这是吞吐上限问题，不是随机误码。
- **parity 补不平**：组内数据块丢 88 个时，即使重传全部 m=64 个 parity，
  可用分片 40+64=104 < k=128，数学上无解。必须重传**数据块**。
- **发送端卡死**：`wait_with_message_pump` 用相对超时、每轮重置，远程桌面持续投递
  输入消息时永不超时 → 卡在 EOT 驻留。另 `run_done_wait` 单轮重传 256 帧 × 100ms
  期间不查 deadline，也会长时间不返回。
- **EOT 刷屏**：采集循环每截到 EOT 都重处理（join 线程池 + 灌 channel），日志上百行。

### 8.2 调整
1. **速率闭环（AIMD）**：接收端按 seq 连续性算真实接收率 quality，发送端每收到新
   REPORT 就调帧间隔——quality<70 乘性放慢 +50%（封顶 1000ms），>95 加性加快 -15%
   （不低于用户基线）。未知容量链路的经典收敛律，无需预先标定上限。
2. **数据块 ARQ**：REPORT 增加缺失数据块位图（bit i of byte b = 块 b*8+i）。
   发送端按位图逐块重传数据块（从文件重读），不再只重传 parity。
3. **ARQ 期间逐帧查 deadline + 停滞检测**：连续 8 轮缺失数无下降即放弃，避免死循环。
4. **反馈线程前移到传输开始前**：速率闭环要在发送过程中读 quality，不能等 EOT。
5. **EOT 去重**：采集循环只处理首次 EOT。
6. **日志**：每行本地时间戳 + 规范格式 + 覆盖写 `optrans.log`（逐行 flush，可定位卡点）。

### 8.3 边界
- FEC parity 仍随数据帧发送（保留盲发兜底）；用 ARQ 替代 FEC 以省 38% 空口是下一步
  优化，需在 ARQ 稳定后单独验证。
- 速率闭环依赖剪贴板反馈的延迟；延迟未实测标定，AIMD 在慢反馈下收敛较慢但不会发散。

---

## 9. beta.3 优化（实测基线：20MB/161s/130KB/s）

beta.2 首次跑通（161s，SHA 通过），耗时分解为：数据帧 83s + 校验帧 51s + 节拍开销 27s。
据此做四项优化：

### 9.1 固定节拍（-17%）
旧实现每帧「先绘制（含 DwmFlush ~40ms）再等满 interval」，200ms 被拉成 240ms。
改为 `wait = interval − 本帧已耗时`，长期帧率严格 = 1/interval。

### 9.2 校验帧减量（-29%）
每组只发前 `m_eff` 个 parity（反馈模式默认 16，`--fec-parity` 可覆写）。
依据：实测组缺口仅 2~5 块，125 数据 + 16 校验 = 141 ≥ k=128，仍可恢复。
省下 4×(64−16)=192 帧。剩余缺口由 ARQ 按缺失块位图补数据块。

### 9.3 只刷帧区域（压小节拍开销）
`update_bitmap` 不再整窗 `fill(0)`（每帧 10.9MB memset），`InvalidateRect` 只标记
帧图案矩形，`WM_PAINT` 按 `rcPaint` 脏矩形 `SetDIBitsToDevice`（10.9MB → 2.5MB）。
边距在首帧整窗刷黑后不再重绘。

### 9.4 速率控制器支持下探
新增 `RateController`：连续两个高质量窗口就加性加速（−10%），劣化则把该点记为
`floor`（+10ms）并乘性放慢，此后不再下探到 `floor` 以下——避免在坏点震荡。
默认帧间隔由 100ms 改为 200ms（实测拐点），控制器再自动往 120ms 试探。

### 9.5 接收端降过采样
按相邻新 seq 的到达间隔估计帧周期（EMA），对「同帧重复截图」睡 1/4 周期（≤40ms），
把 3.7× 过采样降到约 2×，降低截屏占空比（原 79%）。

### 9.6 ARQ 收口改进
每轮重传后等待**新的** REPORT（最多 2.5s）再决定下一轮，避免对着旧缺口重复重传。
