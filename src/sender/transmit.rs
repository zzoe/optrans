//! 发送编排模块
//!
//! 发送主控逻辑：读取文件 → 块级 FEC 编码 → 帧构建 → 灰度渲染 → 循环显示 → EOT。
//!
//! v0.26: 块级 FEC（前向纠错）。数据块分组后生成 RS 校验分片，
//! 数据帧与校验帧交错发送，接收端收到任意 k 个分片即可恢复该组。
//!
//! 发送端需要全屏置顶窗口，仅 Windows 支持；其他平台 `run_send` 返回
//! `UnsupportedPlatform`。

// 发送路径整体为 Windows-only（非 Windows 平台仅提供 run_send 存根），
// 这些函数/导入在非 Windows 平台不被引用。
#![cfg_attr(
    not(target_os = "windows"),
    allow(dead_code, unused_imports, unused_variables)
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use crate::common::constants;
use crate::common::error::{OptransError, OptransResult};
use crate::common::fec::{FecEncoder, FecParams, fec_group_count, group_to_block};
use crate::common::types::{BlockData, GrayEncodingConfig, MetaPayload};
use crate::encoder::frame::Frame;
use crate::encoder::render::render_frame_default;
#[cfg(target_os = "windows")]
use crate::platform::win32::helpers::DisplayGuard;
#[cfg(target_os = "windows")]
use crate::platform::win32::window::SenderWindow;
use crate::sender::chunker::read_blocks_range;

use log::{debug, info, warn};

/// 反馈模式下等待接收端锁定 meta 的告警间隔。
///
/// 发送端会一直停留在元数据页，直到收到接收端确认（REPORT）后才开始发送；
/// 因此谁先打开都能正确工作。此间隔只用于周期性提示，不是超时。
const META_LOCK_TIMEOUT_MS: u64 = 5000;

/// meta 重发间隔（接收端一次全屏扫描通常 <300ms，此间隔保证 5s 内多次采样）
const META_RESEND_MS: u64 = 250;

/// 未收到 DONE 时重新广播元数据的时长（发送端先开/接收端重启时可重新锁定）
const META_REBROADCAST_MS: u64 = 3000;

/// 无反馈模式没有锁定信号，无法循环重发；把单次驻留从 100ms 拉长到 600ms，
/// 让接收端 Phase 1 的全屏扫描（单轮可能 >100ms）至少有一次完整覆盖机会。
const META_DWELL_NO_FEEDBACK_MS: u64 = 600;

/// EOT 帧驻留时间（ms）
///
/// 必须是帧间隔的十几倍：远程桌面链路实测丢帧 ~40%，EOT 只驻留一个帧周期
/// 时有近一半概率整帧被编码器丢掉，接收端永远等不到结束信号（实测症状：
/// 数据全部收齐后仍持续截屏，只能 Ctrl+C）。1.5s ≈ 15 个帧周期，全丢概率
/// 可忽略。
const EOT_DWELL_MS: u64 = 1500;

/// 将字节数组格式化为十六进制字符串
fn hex_str(data: &[u8]) -> String {
    data.iter()
        .map(|b| format!("{:02x}", b))
        .collect::<Vec<_>>()
        .join("")
}

/// 根据屏幕尺寸和编码参数，计算每帧能容纳的最大载荷字节数
///
/// 从屏幕尺寸反推容量，而非从固定的 BLOCK_SIZE 正推帧尺寸。
fn calculate_frame_capacity(
    module_pixels: u32,
    gray_config: &GrayEncodingConfig,
    frame_margin: u32,
) -> (u32, u32, usize) {
    let (screen_w, screen_h) = crate::platform::screen_size();

    let modules_w = ((screen_w as u32).saturating_sub(frame_margin * 2)) / module_pixels;
    // 顶部进度带从帧容量里扣除：UI 带 + 帧边距是两段独立的区域，
    // 帧图案必须整体下移 UI_BAND，否则进度条会挤占 finder 上方的静默区。
    let ui_band = crate::common::constants::UI_BAND_PX;
    let modules_h = ((screen_h as u32).saturating_sub(frame_margin * 2 + ui_band)) / module_pixels;

    let (m_w, m_h, payload) = frame_capacity_for_modules(modules_w, modules_h, gray_config);
    (m_w, m_h, payload)
}

/// 核心容量计算：给定模块尺寸和编码参数，返回有效帧尺寸和最大 payload
fn frame_capacity_for_modules(
    modules_w: u32,
    modules_h: u32,
    gray_config: &GrayEncodingConfig,
) -> (u32, u32, usize) {
    use crate::common::reed_solomon_utils::rs_payload_capacity;

    let min_w = 194u32;
    let modules_w = modules_w.max(min_w);
    let modules_h = modules_h.max(50u32);

    let total = modules_w * modules_h;
    let finder_modules = 3 * 49u32;
    let format_modules = 2 * (modules_w.saturating_sub(14));
    let available_data_modules = total.saturating_sub(finder_modules + format_modules);

    let gray_levels = gray_config.levels;
    let available = available_data_modules as usize;
    let max_rs_encoded: usize = match gray_levels {
        2 => available / 8,
        4 => available / 4,
        8 => (available * 3) / 8,
        16 => available / 2,
        _ => available / 8,
    };

    let max_payload = rs_payload_capacity(max_rs_encoded);

    (modules_w, modules_h, max_payload)
}

/// 发送端反馈链路：独立线程读剪贴板 → 覆盖写共享快照（纯状态，不碰渲染/显示）。
///
/// 传输**开始前**启动：速率闭环要在发送过程中读 quality 动态调帧间隔，
/// 不能等 EOT 后才起线程（旧实现在 EOT 驻留阶段才进 DONE_WAIT，反馈线程
/// 从未运行，这是上一轮"零重传"的直接原因之一）。
#[cfg(target_os = "windows")]
struct FeedbackLink {
    snapshot: Arc<std::sync::Mutex<crate::common::feedback::FeedbackSnapshot>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

#[cfg(target_os = "windows")]
impl FeedbackLink {
    /// `expected_session`: 本次文件会话标识（meta.sha256 前 4 字节）。
    /// 只接受该会话的报文，避免剪贴板里上一轮残留的 REPORT 被误当成本次
    /// 锁定信号（否则会提前开跑并把会话绑定到旧 id，后续真实反馈全被丢弃）。
    fn start(expected_session: u32) -> (Self, u16) {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        // 先同步读一次当前剪贴板，记录本会话残留 REPORT 的序号作为基线。
        // 只有出现「与基线不同」的序号才算接收端真正开始回报（锁定），
        // 避免上一轮同文件传输留下的 REPORT 被误当成本轮锁定信号。
        let baseline_seq = {
            use crate::platform::feedback_channel::FeedbackChannel;
            let ch = crate::platform::feedback_channel::ClipboardChannel::default_for_platform();
            match ch.try_recv() {
                Ok(Some(crate::common::feedback::FeedbackMsg::Report {
                    session_id,
                    report_seq,
                    ..
                })) if session_id == expected_session => report_seq,
                _ => 0,
            }
        };

        let snapshot = Arc::new(Mutex::new(crate::common::feedback::FeedbackSnapshot::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let snap = Arc::clone(&snapshot);
        let st = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            use crate::platform::feedback_channel::FeedbackChannel;
            let channel =
                crate::platform::feedback_channel::ClipboardChannel::default_for_platform();
            let mut last_logged_seq = 0u16;
            while !st.load(Ordering::SeqCst) {
                match channel.try_recv() {
                    Ok(Some(msg)) => {
                        // 只处理本次会话的报文；无会话字段的 HELLO/RATE 不进快照
                        if msg.session_id() != Some(expected_session) {
                            thread::sleep(std::time::Duration::from_millis(50));
                            continue;
                        }
                        let mut g = snap.lock().unwrap();
                        let before = g.report_seq();
                        if g.ingest(&msg) && g.report_seq() != before {
                            debug!(
                                "反馈读取: report_seq={} quality={}% 缺 {} 块 done={:?}",
                                g.report_seq(),
                                g.quality(),
                                g.missing_blocks().len(),
                                g.done()
                            );
                            if last_logged_seq == 0 {
                                info!("首次收到接收端反馈（反馈通道确认贯通）");
                            }
                            last_logged_seq = g.report_seq();
                        }
                    }
                    // 没报文/瞬时不可用：静默，避免刷屏
                    Ok(None) => {}
                    Err(e) => debug!("读剪贴板失败: {}", e),
                }
                thread::sleep(std::time::Duration::from_millis(50));
            }
        });
        (
            Self {
                snapshot,
                stop,
                handle: Some(handle),
            },
            baseline_seq,
        )
    }

    fn snapshot(&self) -> Arc<std::sync::Mutex<crate::common::feedback::FeedbackSnapshot>> {
        Arc::clone(&self.snapshot)
    }

    /// 读一次快照摘要：(report_seq, quality, 缺失块数, 样本量, done)
    fn peek(
        &self,
    ) -> (
        u16,
        u8,
        usize,
        u16,
        Option<crate::common::feedback::DoneResult>,
    ) {
        let g = self.snapshot.lock().unwrap();
        (
            g.report_seq(),
            g.quality(),
            g.missing_blocks().len(),
            g.window_total(),
            g.done(),
        )
    }

    /// 缺失的具体块号（进度条红色标记用）
    fn peek_missing(&self) -> Vec<u32> {
        self.snapshot.lock().unwrap().missing_blocks()
    }

    fn shutdown(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for FeedbackLink {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// AIMD 帧间隔控制器：质量差乘性放慢，质量好加性试探加速。
///
/// 理论依据：远程桌面视频管线有固定渲染/编码吞吐上限，发送速率超过上限时
/// 中间帧被管线合并丢弃（实测 seq 成段跳空 84/66/40 帧），丢帧是结构性的而非
/// 随机误码——FEC/ARQ 都补不回带宽，唯一正解是把速率降到管线能完整呈现的水平。
/// AIMD 是未知容量链路的经典收敛律（TCP 拥塞控制同族），无需预先标定上限。
///
/// 试探（probe）：连续两个高质窗口就小幅加速，逐步逼近真实拐点；
/// 一旦某速率出现劣化，把该点记为 `floor`（+10ms 余量），此后不再下探到它以下，
/// 避免在坏点上来回震荡。
struct RateController {
    interval: u64,
    floor: u64,
    good_windows: u8,
}

impl RateController {
    fn new(base: u64) -> Self {
        Self {
            interval: base.max(20),
            // 初始允许下探到基线的 60%（不低于 60ms）
            floor: (base * 6 / 10).max(60),
            good_windows: 0,
        }
    }

    fn interval(&self) -> u64 {
        self.interval
    }

    /// 用一份 REPORT 的 (quality, 样本量) 更新控制器；返回新间隔（若已变化）
    fn observe(&mut self, quality: u8, samples: u16) -> Option<u64> {
        if samples < 3 {
            return None; // 样本太少，判断不可靠
        }
        let old = self.interval;
        if quality < 70 {
            // 劣化：把当前间隔记为不可下探的下限，并乘性放慢
            self.floor = self.floor.max(self.interval.saturating_add(10));
            self.interval = (self.interval.saturating_mul(3) / 2).min(1000);
            self.good_windows = 0;
        } else if quality > 95 {
            self.good_windows = self.good_windows.saturating_add(1);
            if self.good_windows >= 2 {
                let step = (self.interval / 10).max(10);
                self.interval = self.interval.saturating_sub(step).max(self.floor);
                self.good_windows = 0;
            }
        } else {
            self.good_windows = 0;
        }
        if self.interval != old {
            Some(self.interval)
        } else {
            None
        }
    }
}

/// 传输中增量重传的调度常量
const RETRANSMIT_CHECK_EVERY: u32 = 4; // 每发约 4 帧检查一次最新 REPORT
const RETRANSMIT_INJECT_EVERY: u32 = 8; // 每约 8 帧最多插入 1 个重传帧

/// 传输中增量重传调度器（纯状态机，便于单测）
///
/// 渲染线程每发一帧推进计数器：定期读取最新 REPORT，用缺失块位图重建待重传
/// 队列；注入重传帧受频率上限约束，避免挤占正常数据帧。无反馈/无缺口时队列
/// 始终为空，行为与旧实现完全一致。
struct RetransmitScheduler {
    last_report_seq: u16,
    pending: std::collections::VecDeque<u32>,
    /// 本次报告轮次内已重传的块，避免同一轮重复补同一块
    sent_this_round: std::collections::HashSet<u32>,
    since_check: u32,
    since_inject: u32,
}

impl RetransmitScheduler {
    fn new() -> Self {
        Self {
            last_report_seq: 0,
            pending: std::collections::VecDeque::new(),
            sent_this_round: std::collections::HashSet::new(),
            since_check: 0,
            since_inject: 0,
        }
    }

    /// 每发出一个正常帧调用一次
    fn on_frame_sent(&mut self) {
        self.since_check = self.since_check.saturating_add(1);
        self.since_inject = self.since_inject.saturating_add(1);
    }

    /// 是否到了检查最新 REPORT 的时机
    fn check_due(&self) -> bool {
        self.since_check >= RETRANSMIT_CHECK_EVERY
    }

    /// 是否到了可注入重传帧的时机
    fn inject_due(&self) -> bool {
        !self.pending.is_empty() && self.since_inject >= RETRANSMIT_INJECT_EVERY
    }

    /// 复位检查计数（本轮已检查过报告）
    fn clear_check(&mut self) {
        self.since_check = 0;
    }

    /// 用最新 REPORT 重建队列；返回是否接受了新报告
    ///
    /// 只接受 report_seq 变化（FeedbackSnapshot 已过滤过期报文）；新一轮报告
    /// 会清空「本轮已发」，允许再次补发仍缺失的块。
    fn update_report(&mut self, report_seq: u16, missing: &[u32]) -> bool {
        if report_seq == 0 || report_seq == self.last_report_seq {
            return false;
        }
        self.last_report_seq = report_seq;
        self.pending.clear();
        self.sent_this_round.clear();
        let mut seen = std::collections::HashSet::new();
        for &b in missing {
            if seen.insert(b) {
                self.pending.push_back(b);
            }
        }
        self.since_check = 0;
        self.since_inject = 0;
        true
    }

    /// 取出下一个待重传块（跳过本轮已发的）
    fn next_retransmit(&mut self) -> Option<u32> {
        while let Some(b) = self.pending.pop_front() {
            if self.sent_this_round.insert(b) {
                self.since_inject = 0;
                return Some(b);
            }
        }
        None
    }
}

/// 读取指定块并渲染成一帧重传数据帧；返回 false 表示像素管道已关闭（应停止渲染）
#[allow(clippy::too_many_arguments)]
fn render_retransmit_frame(
    tx: &std::sync::mpsc::SyncSender<Vec<u8>>,
    path: &Path,
    block_size: usize,
    block_idx: u32,
    seq: u16,
    total_blocks: u32,
    module_pixels: u32,
    modules_w: u32,
    modules_h: u32,
    gray: &GrayEncodingConfig,
    heartbeat: bool,
    encoding_mode_bit: u8,
) -> bool {
    let blocks = match read_blocks_range(path, block_size, block_idx, 1) {
        Ok(b) => b,
        Err(e) => {
            warn!("增量重传读取块 {} 失败: {}", block_idx, e);
            return true;
        }
    };
    if blocks.is_empty() {
        return true;
    }
    let refs: Vec<&BlockData> = blocks.iter().collect();
    let frame = match Frame::new_data_merged(&refs, seq, total_blocks, encoding_mode_bit) {
        Ok(f) => f,
        Err(e) => {
            warn!("增量重传构帧失败（块 {}）: {}", block_idx, e);
            return true;
        }
    };
    debug!("  [RETX] seq={} block={}", seq, block_idx);
    let pixels = render_frame_default(&frame, module_pixels, modules_w, modules_h, gray, heartbeat);
    tx.send(pixels).is_ok()
}

/// 执行发送操作的主入口（仅 Windows：发送端需要全屏置顶窗口）
/// `feedback`: Some = 启用带外反馈（速率闭环 + 按缺失块位图 ARQ 重传）。
/// `parity_shards_per_group`: 每组实际发送的 parity 分片数（≤ 内部 m）。
///   反馈模式下默认给 16：实测每组只缺 2~5 块，16 个 parity 足以覆盖，
///   却比全量 64 个少发 48×4=192 帧（约 29% 空口时间）。
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
pub fn run_send(
    path: PathBuf,
    gray_levels: u32,
    module_pixels: u32,
    interval_ms: u64,
    feedback: Option<crate::platform::feedback_channel::FeedbackConfig>,
    parity_shards_per_group: u16,
) -> OptransResult<()> {
    // FEC 参数固定为工程默认值：接收端从元数据读取，用户无需配置
    let fec = FecParams::default();
    crate::common::types::validate_module_pixels(module_pixels)?;
    let frame_margin = constants::FRAME_MARGIN_PX_DEFAULT;
    let enable_heartbeat = true;

    // 验证灰度级数（M8：非法值直接报错，不再警告后继续——非法 levels 会
    // 在灰度表构建时下溢/除零）
    crate::common::types::validate_gray_levels(gray_levels)?;

    // 灰度编码配置
    let gray_config = GrayEncodingConfig::new(gray_levels)?;
    // encoding_mode_bit: 2级灰度=二值模式=bit0, 其他=灰度模式=bit1
    let encoding_mode_bit: u8 = if gray_levels == 2 { 0 } else { 1 };

    debug!(
        "灰度配置: {} 级, 编码模式位={}",
        gray_levels, encoding_mode_bit
    );

    // 阻止系统在传输期间睡眠/熄屏/锁屏（RAII，函数返回时自动恢复）
    let _display_guard = DisplayGuard::new();

    // 1. 根据屏幕尺寸计算每帧最大容量
    let (modules_w, modules_h, max_payload_per_frame) =
        calculate_frame_capacity(module_pixels, &gray_config, frame_margin);

    if max_payload_per_frame <= 4 {
        return Err(OptransError::InvalidArgument(
            "屏幕尺寸不足以容纳任何数据帧，请增大窗口或减小 module_pixels".to_string(),
        ));
    }

    // 多块合并格式每块 overhead：2B count + (4B index + 4B len) × N
    // 最少 1 块 → 10B overhead → block_size = max_payload - 10
    let block_size = max_payload_per_frame.saturating_sub(10);

    // 2. 流式扫描文件（M10 第一遍读：SHA-256 + 块长度表，不驻留文件内容）
    let scan = crate::sender::chunker::scan_file(Path::new(&path), block_size)?;

    let total_blocks = scan.total_blocks();
    let fec_k = fec.k as u16;
    let fec_m = fec.m as u16;
    let fec_groups = fec_group_count(scan.block_sizes.len(), fec.k);
    // FEC 分片长度 = block_size（最后一块数据补零到此长度）
    let fec_shard_size = block_size as u32;

    info!(
        "文件: {} ({} bytes, {} 块, 每块≤{}B)",
        scan.file_name, scan.file_size, total_blocks, block_size
    );
    info!("SHA-256: {}", hex_str(&scan.sha256));
    info!(
        "FEC: {} 组, k={} m={} (容错 {:.0}%), 分片长度={}B",
        fec_groups,
        fec_k,
        fec_m,
        fec_m as f64 / (fec_k + fec_m) as f64 * 100.0,
        fec_shard_size
    );

    // 3. 块级 FEC 编码（M10：逐组第二遍读取块数据，仅校验分片常驻）
    // Arc 共享：渲染线程发正常 parity 帧、主显示线程 EOT 后按需重传，都要读它。
    let parity_shards = Arc::new(build_parity_shards_streaming(
        Path::new(&path),
        &scan,
        block_size,
        fec,
    )?);

    // 4. 构建 MetaPayload（含 FEC 参数）
    let meta = MetaPayload {
        file_name: scan.file_name.clone(),
        file_size: scan.file_size,
        sha256: scan.sha256,
        total_blocks,
        fec_k,
        fec_m,
        fec_groups,
        fec_shard_size,
        protocol_version: crate::common::types::META_PROTOCOL_VERSION,
    };

    // 5. 预构建元数据帧和 EOT 帧
    let meta_frame = Frame::new_metadata(&meta, 0)?;
    // 帧计划（M10：轻量索引，帧载荷在渲染线程中惰性生成）
    let data_plan = plan_data_frames(&scan.block_sizes, max_payload_per_frame);
    let total_data_frames = data_plan.len();
    // 校验帧计划：按需截断到每组 m_eff 个（反馈模式默认 16，省大量空口）
    let m_eff = parity_shards_per_group.max(1).min(fec.m as u16);
    let mut parity_plan = plan_parity_frames(
        &parity_shards,
        1u16.wrapping_add(total_data_frames as u16),
        fec.m,
    );
    parity_plan.retain(|e| e.parity_idx < m_eff);
    // EOT seq = 1(meta) + 数据帧数 + 校验帧数（wrapping 与帧计划分配一致）
    let total_parity_frames = parity_plan.len();
    let eot_seq = 1u16
        .wrapping_add(total_data_frames as u16)
        .wrapping_add(total_parity_frames as u16);
    let eot_frame = Frame::new_eot(eot_seq)?;

    // 6. 创建全屏最大化窗口
    let mut window = SenderWindow::create_sized(module_pixels, modules_w, modules_h, frame_margin)?;

    info!(
        "帧尺寸: {}w×{}h modules ({}×{}px, max_payload={}B)",
        modules_w,
        modules_h,
        modules_w * module_pixels,
        modules_h * module_pixels,
        max_payload_per_frame
    );
    info!(
        "开始发送: {} 数据帧 + {} 校验帧（每组 {} 个 parity，上限 {}）= {} 总帧数",
        total_data_frames,
        total_parity_frames,
        m_eff,
        fec.m,
        total_data_frames + total_parity_frames
    );

    // ── 反馈链路：传输前启动（meta 锁定握手 + 速率闭环全程可用）──
    // baseline: 启动瞬间剪贴板里本会话残留 REPORT 的序号，锁定判定要等序号变化
    let mut lock_baseline = 0u16;
    let fb_link = if feedback.is_some() {
        // 会话标识与接收端一致：meta.sha256 前 4 字节（LE）
        let session_id = u32::from_le_bytes([
            scan.sha256[0],
            scan.sha256[1],
            scan.sha256[2],
            scan.sha256[3],
        ]);
        let (link, baseline) = FeedbackLink::start(session_id);
        lock_baseline = baseline;
        if baseline != 0 {
            info!(
                "剪贴板存在本文件上一轮的反馈残留（report_seq={}），等待新回报",
                baseline
            );
        }
        Some(link)
    } else {
        None
    };

    // ── 发送元数据帧（始终二值渲染） ──
    if !window.process_messages() {
        info!("用户中止发送");
        return Ok(());
    }
    // 进度带总帧数 = 1(元数据) + 数据帧 + 校验帧；已发送计数从元数据帧起算
    let progress_total = 1u32
        .wrapping_add(total_data_frames as u32)
        .wrapping_add(total_parity_frames as u32);
    let mut progress_sent: u32 = 0;
    // 先把空进度条画出来：窗口此时尚未显示任何图案，进度带就是「窗口已就位」的可见标志
    window.update_progress(&crate::sender::progress::ProgressView {
        sent: 0,
        total: progress_total,
        missing_blocks: &[],
        total_blocks,
    });
    {
        let meta_gray_config = GrayEncodingConfig::new(2)?;
        let pixels = render_frame_default(
            &meta_frame,
            module_pixels,
            modules_w,
            modules_h,
            &meta_gray_config,
            false,
        );
        progress_sent += 1;

        // 反馈模式：循环重画 meta，**一直停留在此页**，直到收到本次会话的首份
        // REPORT（=接收端已锁定）。这样发送端先开、接收端后开都没有问题；
        // 无反馈时保持原单次驻留行为。
        let mut shown = 0u32;
        let mut last_wait_log = std::time::Instant::now();
        loop {
            window.update_bitmap(&pixels);
            window.update_progress(&crate::sender::progress::ProgressView {
                sent: progress_sent,
                total: progress_total,
                missing_blocks: &[],
                total_blocks,
            });
            shown += 1;
            if shown == 1 {
                debug!("  [META] seq={}", meta_frame.sequence());
            }

            let Some(link) = &fb_link else {
                info!(
                    "□ 元数据帧已显示，{}ms 后开始发送（无反馈：无法确认锁定）...",
                    META_DWELL_NO_FEEDBACK_MS
                );
                if !window.wait_with_message_pump(META_DWELL_NO_FEEDBACK_MS) {
                    info!("用户中止发送");
                    return Ok(());
                }
                break;
            };

            let seq = link.peek().0;
            if seq != 0 && seq != lock_baseline {
                info!("✅ 接收端已确认元数据（第 {} 次显示），开始传输", shown);
                break;
            }
            if shown == 1 {
                info!(
                    "□ 元数据帧已显示，停留在元数据页等待接收端确认（每 {}ms 重发）...",
                    META_RESEND_MS
                );
            }
            if last_wait_log.elapsed() >= std::time::Duration::from_millis(META_LOCK_TIMEOUT_MS) {
                warn!("仍在等待接收端确认元数据：请确认接收端已启动、且两端剪贴板通道可用");
                last_wait_log = std::time::Instant::now();
            }
            if !window.wait_with_message_pump(META_RESEND_MS) {
                info!("用户中止发送");
                return Ok(());
            }
        }
    }

    // ── 阶段 1: 帧计划（数据帧 + 校验帧交错排列，M10 流式：不驻留帧/块数据） ──
    let total_frames = data_plan.len() + parity_plan.len();
    info!("▶ 帧计划就绪（{} 帧，交错），启动渲染线程...", total_frames);

    // ── 阶段 2: 流式渲染线程 (异步) + display loop (严格串行) ──
    // M10: 渲染线程按帧计划逐个第二遍读取块数据、惰性构帧并渲染，
    // 内存中常驻的只有 FEC 校验分片（1 个渲染在途帧 + channel 容量 2 的像素缓冲）。
    // 有界 channel（容量 2）：防止 display loop 变慢时渲染线程堆积像素缓冲区导致 OOM。
    let (render_tx, render_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(2);

    let render_gray = gray_config.clone();
    let render_path = path.clone();
    let render_parity = Arc::clone(&parity_shards);
    // 渲染线程读取同一份反馈快照，用于传输中增量重传（无反馈时为 None）
    let rt_snapshot = fb_link.as_ref().map(|l| l.snapshot());
    thread::spawn(move || {
        let emit = |frame: &Frame| -> bool {
            let pixels = render_frame_default(
                frame,
                module_pixels,
                modules_w,
                modules_h,
                &render_gray,
                enable_heartbeat,
            );
            render_tx.send(pixels).is_ok()
        };

        let mut sched = rt_snapshot.as_ref().map(|_| RetransmitScheduler::new());
        // 重传帧使用独立序号，接在 EOT 之后，避免与正常帧/EOT 冲突
        let mut rt_seq = eot_seq;
        // 每发完一个正常帧调用：按节奏检查反馈并按上限插入一个重传帧
        let post_frame = |sched: &mut Option<RetransmitScheduler>, rt_seq: &mut u16| -> bool {
            let (Some(s), Some(snap)) = (sched.as_mut(), rt_snapshot.as_ref()) else {
                return true;
            };
            s.on_frame_sent();
            if s.check_due() {
                s.clear_check();
                let (seq, missing) = {
                    let g = snap.lock().unwrap();
                    (g.report_seq(), g.missing_blocks())
                };
                s.update_report(seq, &missing);
            }
            if s.inject_due() {
                if let Some(block_idx) = s.next_retransmit() {
                    *rt_seq = rt_seq.wrapping_add(1);
                    return render_retransmit_frame(
                        &render_tx,
                        &render_path,
                        block_size,
                        block_idx,
                        *rt_seq,
                        total_blocks,
                        module_pixels,
                        modules_w,
                        modules_h,
                        &render_gray,
                        enable_heartbeat,
                        encoding_mode_bit,
                    );
                }
            }
            true
        };

        // 数据帧：逐帧第二遍读取所需块（每帧至多 max_payload_per_frame 字节）
        for entry in &data_plan {
            let blocks = match crate::sender::chunker::read_blocks_range(
                &render_path,
                block_size,
                entry.start_block,
                entry.block_count,
            ) {
                Ok(b) => b,
                Err(e) => {
                    warn!("读取数据块失败（起始块 {}）: {}", entry.start_block, e);
                    return;
                }
            };
            let refs: Vec<&BlockData> = blocks.iter().collect();
            let seq = entry.seq;
            let frame = match Frame::new_data_merged(&refs, seq, total_blocks, encoding_mode_bit) {
                Ok(f) => f,
                Err(e) => {
                    warn!("构建数据帧失败（seq={}）: {}", seq, e);
                    return;
                }
            };
            debug!(
                "  [DATA] seq={} blocks={}-{}",
                seq,
                entry.start_block,
                entry.start_block + entry.block_count - 1
            );
            if !emit(&frame) {
                return;
            }
            if !post_frame(&mut sched, &mut rt_seq) {
                return;
            }
        }

        // 校验帧：按交错序逐个取常驻校验分片
        for entry in &parity_plan {
            let frame = match Frame::new_parity(
                entry.seq,
                entry.group_idx,
                entry.parity_idx,
                total_blocks,
                &render_parity.groups[entry.group_idx as usize][entry.parity_idx as usize],
                encoding_mode_bit,
            ) {
                Ok(f) => f,
                Err(e) => {
                    warn!("构建校验帧失败（seq={}）: {}", entry.seq, e);
                    return;
                }
            };
            debug!(
                "  [PARITY] seq={} g={} p={}",
                entry.seq, entry.group_idx, entry.parity_idx
            );
            if !emit(&frame) {
                return;
            }
            if !post_frame(&mut sched, &mut rt_seq) {
                return;
            }
        }
        // render_tx dropped → display loop 的 rx.recv() 返回 Err
    });

    // display loop: 严格串行，按自适应间隔显示
    // 反馈启用时：每收到新 REPORT 用 quality 调整间隔（AIMD 速率闭环，
    // 把发送速率降到远程桌面管线能完整呈现的水平，根治结构性丢帧）
    //
    // 固定节拍：等待时间 = 间隔 − 本帧已耗时。旧实现每帧先绘制（含 DwmFlush，
    // 约 40ms）再等满 interval，实测 200ms 被拉成 240ms（慢 20%）。
    let mut rate = RateController::new(interval_ms);
    let mut last_seen_report = 0u16;
    // 反馈健康度：数据阶段开始计时 + 是否收到过任何 REPORT。
    // 剪贴板通道可能整体不通（远程桌面禁用、权限受限等），此时重传/ARQ
    // 全都无从谈起，只能降级为盲发并尽快结束，避免无谓等待。
    let data_phase_start = std::time::Instant::now();
    let mut any_report = fb_link.as_ref().map(|l| l.peek().0 != 0).unwrap_or(false);
    let mut warned_no_report = false;
    for pixels in render_rx.into_iter() {
        let frame_start = std::time::Instant::now();
        if !window.process_messages() {
            info!("用户中止发送");
            return Ok(());
        }

        if let Some(link) = &fb_link {
            let (seq, q, missing, wt, _done) = link.peek();
            if seq != 0 {
                any_report = true;
                if seq != last_seen_report {
                    last_seen_report = seq;
                    if let Some(next) = rate.observe(q, wt) {
                        info!(
                            "速率闭环: 质量 {}% / 缺 {} 块 → 帧间隔 {}ms → {}ms",
                            q,
                            missing,
                            rate.interval(),
                            next
                        );
                    }
                }
            }
        }
        // 数据阶段超过 5s 仍没有任何反馈：告警一次，之后继续盲发
        if fb_link.is_some()
            && !any_report
            && !warned_no_report
            && data_phase_start.elapsed() >= std::time::Duration::from_secs(5)
        {
            warn!("数据阶段已超过 5s 未收到任何反馈（剪贴板通道可能不通），继续盲发");
            warned_no_report = true;
        }

        // 先刷进度带（独立 WM_PAINT，不 flush），再由 update_bitmap 刷帧并统一 flush
        let missing_now = fb_link
            .as_ref()
            .map(|l| l.peek_missing())
            .unwrap_or_default();
        window.update_progress(&crate::sender::progress::ProgressView {
            sent: progress_sent,
            total: progress_total,
            missing_blocks: &missing_now,
            total_blocks,
        });
        window.update_bitmap(&pixels);
        // 传输中增量重传会额外插入帧，进度不超过总数
        progress_sent = progress_sent.saturating_add(1).min(progress_total);
        // 扣掉本帧已耗时，保证长期帧率 = 1/interval
        let elapsed = frame_start.elapsed().as_millis() as u64;
        let wait = rate.interval().saturating_sub(elapsed);
        if !window.wait_with_message_pump(wait) {
            info!("用户中止发送");
            return Ok(());
        }
    }

    // ── 发送 EOT 帧 ──
    info!("发送 EOT 信号...");
    if !window.process_messages() {
        info!("用户中止发送");
        return Ok(());
    }

    let pixels = render_frame_default(
        &eot_frame,
        module_pixels,
        modules_w,
        modules_h,
        &gray_config,
        false,
    );
    // 全部帧已发出：进度条走到 100%，缺口标记保留到 ARQ 收敛
    let missing_now = fb_link
        .as_ref()
        .map(|l| l.peek_missing())
        .unwrap_or_default();
    window.update_progress(&crate::sender::progress::ProgressView {
        sent: progress_total,
        total: progress_total,
        missing_blocks: &missing_now,
        total_blocks,
    });
    window.update_bitmap(&pixels);
    debug!("  [EOT] seq={}", eot_frame.sequence());

    // EOT 帧驻留，确保接收端有充足时间检测
    info!("EOT 帧驻留 {}ms，等待接收端确认...", EOT_DWELL_MS);
    if !window.wait_with_message_pump(EOT_DWELL_MS) {
        info!("用户中止发送");
        return Ok(());
    }

    // ── 带外反馈：按缺失块位图 ARQ 重传数据块；未完成则重新广播元数据继续 ──
    if let (Some(cfg), Some(link)) = (feedback, &fb_link) {
        // EOT 驻留期间可能刚收到首份报告，这里再确认一次
        let has_report = any_report || link.peek().0 != 0;
        if !has_report {
            // 理论上元数据页会一直等到确认才继续；这里兜底
            warn!("全程未收到接收端反馈，跳过 ARQ 重传（避免无谓等待）");
        } else {
            let mut pass = 0u32;
            loop {
                let outcome = run_arq(
                    &mut window,
                    link,
                    Path::new(&path),
                    block_size,
                    total_blocks,
                    module_pixels,
                    modules_w,
                    modules_h,
                    &gray_config,
                    encoding_mode_bit,
                    &mut rate,
                    eot_seq,
                    progress_total,
                    &cfg,
                )?;
                match outcome {
                    ArqOutcome::Done => break,
                    ArqOutcome::Aborted => {
                        info!("用户中止发送");
                        return Ok(());
                    }
                    ArqOutcome::TimedOut => {
                        pass += 1;
                        // 重新广播元数据：让「发送端先开、接收端后来」或接收端重启
                        // 都能重新锁定，然后继续按缺口重传，直到 DONE。
                        warn!(
                            "第 {} 轮未完成，重新广播元数据并继续等待接收端（缺 {} 块）",
                            pass,
                            link.peek().2
                        );
                        let meta_gray = GrayEncodingConfig::new(2)?;
                        let meta_px = render_frame_default(
                            &meta_frame,
                            module_pixels,
                            modules_w,
                            modules_h,
                            &meta_gray,
                            false,
                        );
                        let seq_before = link.peek().0;
                        let rebroadcast_deadline = std::time::Instant::now()
                            + std::time::Duration::from_millis(META_REBROADCAST_MS);
                        loop {
                            window.update_bitmap(&meta_px);
                            if !window.wait_with_message_pump(META_RESEND_MS) {
                                info!("用户中止发送");
                                return Ok(());
                            }
                            // 有新报告说明接收端在线；或广播时长已到
                            if link.peek().0 != seq_before
                                || std::time::Instant::now() >= rebroadcast_deadline
                            {
                                break;
                            }
                        }
                        // 再显示一次 EOT，让新锁定的接收端进入确认窗口
                        let eot_px = render_frame_default(
                            &eot_frame,
                            module_pixels,
                            modules_w,
                            modules_h,
                            &gray_config,
                            false,
                        );
                        window.update_bitmap(&eot_px);
                        if !window.wait_with_message_pump(EOT_DWELL_MS) {
                            info!("用户中止发送");
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    info!("发送完成，窗口即将关闭");
    Ok(())
}

/// 一轮 ARQ 等待窗口的结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArqOutcome {
    /// 已确认完成（收到 DONE(OK) 或已确知无缺口）
    Done,
    /// 本轮窗口结束仍未完成，可重新广播元数据后继续
    TimedOut,
    /// 用户中止
    Aborted,
}

/// EOT 后的 ARQ 重传循环（Windows 发送端，带反馈时调用）
///
/// 按接收端 REPORT 的「缺失数据块位图」逐块重传——不再只重传 parity：
/// 组内数据块丢太多时 parity 总量（m=64）填不平（k=128，40+64<128 无解），
/// 必须直接补数据块。每帧前检查 deadline，避免旧实现单轮 256 帧 × 100ms
/// 期间不查超时导致的长时间卡死。
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn run_arq(
    window: &mut SenderWindow,
    link: &FeedbackLink,
    path: &Path,
    block_size: usize,
    total_blocks: u32,
    module_pixels: u32,
    modules_w: u32,
    modules_h: u32,
    gray_config: &GrayEncodingConfig,
    encoding_mode_bit: u8,
    rate: &mut RateController,
    eot_seq: u16,
    progress_total: u32,
    cfg: &crate::platform::feedback_channel::FeedbackConfig,
) -> OptransResult<ArqOutcome> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_millis(cfg.wait_timeout_ms);
    // 重传帧 seq 从 EOT 之后递增：接收端按 seq 去重，固定 seq 会被误判重复而跳过
    let mut retransmit_seq = eot_seq.wrapping_add(1);
    let mut last_missing = usize::MAX;
    let mut stalled_rounds = 0u32;
    let mut last_progress = Instant::now();
    let mut round = 0u32;

    info!("进入 ARQ 等待窗口（超时 {}ms）", cfg.wait_timeout_ms);

    loop {
        if !window.process_messages() {
            info!("用户中止发送");
            return Ok(ArqOutcome::Aborted);
        }

        // 读快照
        let (missing_blocks, done, quality, missing_count, samples, report_seq) = {
            let snap = link.snapshot();
            let g = snap.lock().unwrap();
            (
                g.missing_blocks(),
                g.done(),
                g.quality(),
                g.missing_blocks().len(),
                g.window_total(),
                g.report_seq(),
            )
        };

        if let Some(result) = done {
            match result {
                crate::common::feedback::DoneResult::Ok => {
                    info!("✅ 收到接收端 DONE(OK)，传输确认成功");
                    return Ok(ArqOutcome::Done);
                }
                crate::common::feedback::DoneResult::Fail => {
                    warn!("接收端 DONE(FAIL)：缺口无法在当前条件下补齐");
                    return Ok(ArqOutcome::TimedOut);
                }
            }
        }

        // 缺口位置实时反映到进度条：红标随重传收敛而减少
        window.update_progress(&crate::sender::progress::ProgressView {
            sent: progress_total,
            total: progress_total,
            missing_blocks: &missing_blocks,
            total_blocks,
        });

        // 速率闭环同样作用于重传：劣化就放慢，连续良好就试探加速
        if let Some(next) = rate.observe(quality, samples) {
            info!(
                "ARQ 速率闭环: 质量 {}% / 缺 {} 块 → 帧间隔 {}ms → {}ms",
                quality,
                missing_count,
                rate.interval(),
                next
            );
        }
        let interval = rate.interval();

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            warn!(
                "ARQ 等待超时（缺 {} 块未补齐），重新广播元数据后继续",
                missing_count
            );
            return Ok(ArqOutcome::TimedOut);
        }

        // 无缺口报告：可能已完整但 DONE 还没到，短暂等待。
        // 注意：从未收到过任何 REPORT 时不能判定完成，只能继续等本轮超时。
        if missing_blocks.is_empty() {
            window.wait_with_message_pump(120);
            if report_seq != 0 && last_progress.elapsed() >= Duration::from_secs(8) {
                info!("无缺口且长时间无 DONE，视为已完成收口");
                return Ok(ArqOutcome::Done);
            }
            continue;
        }

        // 进度跟踪：缺失数下降则重置停滞计数
        if missing_count < last_missing {
            last_missing = missing_count;
            stalled_rounds = 0;
            last_progress = Instant::now();
            info!(
                "ARQ 进度: 缺 {} 块 (quality={}%, 帧间隔 {}ms)",
                missing_count, quality, interval
            );
        } else {
            stalled_rounds += 1;
            if stalled_rounds >= 8 {
                warn!(
                    "ARQ 连续 {} 轮无进展（缺 {} 块），重新广播元数据后继续",
                    stalled_rounds, missing_count
                );
                return Ok(ArqOutcome::TimedOut);
            }
        }

        // 重传缺失数据块
        round += 1;
        let mut sent = 0usize;
        for &bidx in &missing_blocks {
            if Instant::now() >= deadline {
                warn!("ARQ 重传期间到达超时");
                break;
            }
            let blocks = match read_blocks_range(path, block_size, bidx, 1) {
                Ok(b) => b,
                Err(e) => {
                    warn!("读取块 {} 失败: {}", bidx, e);
                    continue;
                }
            };
            if blocks.is_empty() {
                continue;
            }
            let refs: Vec<&BlockData> = blocks.iter().collect();
            retransmit_seq = retransmit_seq.wrapping_add(1);
            let frame = match Frame::new_data_merged(
                &refs,
                retransmit_seq,
                total_blocks,
                encoding_mode_bit,
            ) {
                Ok(f) => f,
                Err(e) => {
                    warn!("构建重传块 {} 帧失败: {}", bidx, e);
                    continue;
                }
            };
            let px = render_frame_default(
                &frame,
                module_pixels,
                modules_w,
                modules_h,
                gray_config,
                true,
            );
            let frame_start = Instant::now();
            window.update_bitmap(&px);
            // 与主循环一致的固定节拍
            let elapsed = frame_start.elapsed().as_millis() as u64;
            let wait = interval.saturating_sub(elapsed);
            if !window.wait_with_message_pump(wait) {
                info!("用户中止发送");
                return Ok(ArqOutcome::Aborted);
            }
            sent += 1;
        }

        if sent > 0 {
            info!(
                "ARQ 第 {} 轮: 重传 {} 个数据块（缺 {} 块）",
                round, sent, missing_count
            );
        }

        // 等接收端回传「新一轮」REPORT 再决定下一轮：固定睡眠会对着旧缺口
        // 重复重传同一批块，白耗空口还可能触发停滞计数。
        let seq_before = report_seq;
        let refresh_deadline = Instant::now() + Duration::from_millis(2500);
        loop {
            if !window.process_messages() {
                info!("用户中止发送");
                return Ok(ArqOutcome::Aborted);
            }
            if link.peek().0 != seq_before {
                break; // 收到新报告
            }
            if Instant::now() >= refresh_deadline {
                warn!("等待新 REPORT 超时（2.5s），继续按旧缺口处理");
                break;
            }
            window.wait_with_message_pump(100);
        }
    }
}

/// 数据帧计划条目（M10：轻量索引，帧载荷惰性生成）
struct DataFramePlan {
    /// 帧序号
    seq: u16,
    /// 起始块序号
    start_block: u32,
    /// 合并的块数
    block_count: u32,
}

/// 校验帧计划条目
struct ParityFramePlan {
    /// 帧序号
    seq: u16,
    /// FEC 组号
    group_idx: u16,
    /// 组内校验分片序号
    parity_idx: u16,
}

/// 制定数据帧计划（多块合并），与旧 build_all_frames_interleaved 的合并逻辑逐字节一致
///
/// 块长度取自第一遍扫描的 `block_sizes`，无需驻留块数据。
fn plan_data_frames(block_sizes: &[usize], max_payload_per_frame: usize) -> Vec<DataFramePlan> {
    let mut plan = Vec::new();
    let mut global_seq: u16 = 1; // meta=0，数据帧从 seq=1 开始
    let mut idx = 0usize;

    while idx < block_sizes.len() {
        let start = idx;
        let mut accumulated = 2usize; // 2B count header

        while idx < block_sizes.len() {
            let entry_size = 4 + 4 + block_sizes[idx];
            if accumulated + entry_size > max_payload_per_frame {
                break;
            }
            accumulated += entry_size;
            idx += 1;
        }

        if idx == start {
            break;
        }

        plan.push(DataFramePlan {
            seq: global_seq,
            start_block: start as u32,
            block_count: (idx - start) as u32,
        });
        global_seq = global_seq.wrapping_add(1);
    }

    plan
}

/// 制定校验帧计划：所有组的第 0 个校验分片先发，再第 1 个，...
///
/// 交错使单组内的校验帧在时间上分散，避免 Horizon 连续丢帧导致整组全丢。
/// seq 按实际发送顺序分配，确保接收端漏帧检测（基于 seq 连续性）准确。
fn plan_parity_frames(parity: &ParityShards, first_seq: u16, m: usize) -> Vec<ParityFramePlan> {
    let mut plan = Vec::new();
    let mut global_seq = first_seq;

    for p_idx in 0..m {
        for (g_idx, group_parity) in parity.groups.iter().enumerate() {
            if p_idx < group_parity.len() {
                plan.push(ParityFramePlan {
                    seq: global_seq,
                    group_idx: g_idx as u16,
                    parity_idx: p_idx as u16,
                });
                global_seq = global_seq.wrapping_add(1);
            }
        }
    }

    plan
}

/// FEC 校验分片集合：每组 m 个校验分片
struct ParityShards {
    /// 按 group 组织的校验分片：groups[g] = m 个校验分片
    groups: Vec<Vec<Vec<u8>>>,
}

/// 流式 FEC 编码（M10）：逐组第二遍读取块数据，仅校验分片常驻内存
///
/// 组成员按交叉映射取：组 g 的第 p 个分片是块 `g + p*G`
/// （G = 组数）。连续块因此分散到不同组，连续丢帧不会集中击穿同一组。
/// 不足 k 个成员的组用零分片补齐。
fn build_parity_shards_streaming(
    path: &Path,
    scan: &crate::sender::chunker::FileScan,
    block_size: usize,
    fec: FecParams,
) -> OptransResult<ParityShards> {
    let k = fec.k;
    let encoder = FecEncoder::with_params(fec.k, fec.m)?;

    let total_blocks = scan.block_sizes.len();
    let num_groups = fec_group_count(total_blocks, fec.k) as usize;
    let mut groups: Vec<Vec<Vec<u8>>> = Vec::with_capacity(num_groups);

    // 复用的零分片（不足 k 个的组用零补齐，避免重复分配）
    let zero_shard = vec![0u8; block_size];

    // 交叉映射要按组随机跳读块，复用同一文件句柄，避免每块 open/close
    let mut file = std::fs::File::open(path)?;

    for g in 0..num_groups {
        let mut data_shards: Vec<Vec<u8>> = Vec::with_capacity(k);
        for p in 0..k {
            let block_idx = group_to_block(g as u16, p as u16, num_groups as u32);
            if (block_idx as usize) < total_blocks {
                let mut shard = read_block_at(&mut file, block_size, block_idx)?;
                shard.resize(block_size, 0u8);
                data_shards.push(shard);
            } else {
                data_shards.push(zero_shard.clone());
            }
        }

        let parity = encoder.encode(&data_shards)?;
        groups.push(parity);
    }

    Ok(ParityShards { groups })
}

/// 从已打开文件的指定块位置读取一块（最后一块可能短于 block_size）
fn read_block_at(
    file: &mut std::fs::File,
    block_size: usize,
    block_index: u32,
) -> OptransResult<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(block_index as u64 * block_size as u64))?;
    let mut buf = vec![0u8; block_size];
    let mut filled = 0usize;
    while filled < block_size {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// 发送端存根：非 Windows 平台不支持发送（需要全屏置顶窗口）
#[cfg(not(target_os = "windows"))]
pub fn run_send(
    _path: PathBuf,
    _gray_levels: u32,
    _module_pixels: u32,
    _frame_interval_ms: u64,
    _feedback: Option<crate::platform::feedback_channel::FeedbackConfig>,
    _parity_shards_per_group: u16,
) -> OptransResult<()> {
    Err(OptransError::UnsupportedPlatform(
        "发送端需要全屏置顶窗口，仅支持 Windows；请在 Windows 主机上执行 send",
    ))
}

/// 测试护航（M10）：帧计划 + 流式构帧与旧"全量构帧"逐字节一致
#[cfg(test)]
fn build_frames_from_plan(
    path: &Path,
    block_size: usize,
    data_plan: &[DataFramePlan],
    parity_plan: &[ParityFramePlan],
    parity: &ParityShards,
    total_blocks: u32,
    encoding_mode_bit: u8,
) -> OptransResult<Vec<Frame>> {
    let mut result = Vec::with_capacity(data_plan.len() + parity_plan.len());

    for entry in data_plan {
        let blocks = crate::sender::chunker::read_blocks_range(
            path,
            block_size,
            entry.start_block,
            entry.block_count,
        )?;
        let refs: Vec<&BlockData> = blocks.iter().collect();
        result.push(Frame::new_data_merged(
            &refs,
            entry.seq,
            total_blocks,
            encoding_mode_bit,
        )?);
    }
    for entry in parity_plan {
        result.push(Frame::new_parity(
            entry.seq,
            entry.group_idx,
            entry.parity_idx,
            total_blocks,
            &parity.groups[entry.group_idx as usize][entry.parity_idx as usize],
            encoding_mode_bit,
        )?);
    }

    Ok(result)
}

/// M10 测试护航：流式扫描 / 帧计划 / 流式 FEC 与旧全量路径逐字节一致
#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::FileManifest;
    use std::io::Write;

    /// 写测试文件并返回路径
    fn write_test_file(name: &str, data: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(data).unwrap();
        p
    }

    /// 旧全量 FEC 编码（对照实现，与被删除的 build_parity_shards 逻辑一致）
    fn build_parity_shards_legacy(manifest: &FileManifest, block_size: usize) -> Vec<Vec<Vec<u8>>> {
        let k = constants::FEC_DATA_SHARDS;
        let encoder = FecEncoder::new().unwrap();
        let total_blocks = manifest.blocks.len();
        let num_groups = fec_group_count(total_blocks, k) as usize;
        let mut groups = Vec::with_capacity(num_groups);
        let zero_shard = vec![0u8; block_size];

        for g in 0..num_groups {
            let mut data_shards: Vec<Vec<u8>> = Vec::with_capacity(k);
            for p in 0..k {
                // 与生产实现相同的交叉映射：组 g 的第 p 个分片是块 g + p*G
                let block_idx = group_to_block(g as u16, p as u16, num_groups as u32);
                if (block_idx as usize) < total_blocks {
                    let mut shard = manifest.blocks[block_idx as usize].data.clone();
                    shard.resize(block_size, 0u8);
                    data_shards.push(shard);
                } else {
                    data_shards.push(zero_shard.clone());
                }
            }
            groups.push(encoder.encode(&data_shards).unwrap());
        }
        groups
    }

    #[test]
    fn scan_matches_read_file() {
        let data: Vec<u8> = (0..10000u32).map(|i| (i * 7) as u8).collect();
        let path = write_test_file("optrans_scan_match.dat", &data);
        let block_size = 3000;

        let manifest =
            crate::sender::chunker::read_file_with_block_size(&path, block_size).unwrap();
        let scan = crate::sender::chunker::scan_file(&path, block_size).unwrap();

        assert_eq!(scan.file_name, manifest.file_name);
        assert_eq!(scan.file_size, manifest.file_size);
        assert_eq!(scan.sha256, manifest.sha256);
        let sizes: Vec<usize> = manifest.blocks.iter().map(|b| b.data.len()).collect();
        assert_eq!(scan.block_sizes, sizes);

        // 流式读块与全量分块逐字节一致
        let streamed =
            crate::sender::chunker::read_blocks_range(&path, block_size, 0, scan.total_blocks())
                .unwrap();
        assert_eq!(streamed.len(), manifest.blocks.len());
        for (a, b) in streamed.iter().zip(manifest.blocks.iter()) {
            assert_eq!(a.index, b.index);
            assert_eq!(a.data, b.data);
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn streaming_parity_matches_legacy() {
        let data: Vec<u8> = (0..50000u32).map(|i| (i * 13) as u8).collect();
        let path = write_test_file("optrans_parity_match.dat", &data);
        let block_size = 4096;

        let manifest =
            crate::sender::chunker::read_file_with_block_size(&path, block_size).unwrap();
        let scan = crate::sender::chunker::scan_file(&path, block_size).unwrap();

        let legacy = build_parity_shards_legacy(&manifest, block_size);
        let streaming =
            build_parity_shards_streaming(&path, &scan, block_size, FecParams::default()).unwrap();

        assert_eq!(streaming.groups.len(), legacy.len());
        for (a, b) in streaming.groups.iter().zip(legacy.iter()) {
            assert_eq!(a, b);
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn frame_plan_matches_legacy_sequence() {
        let data: Vec<u8> = (0..30000u32).map(|i| (i * 31) as u8).collect();
        let path = write_test_file("optrans_frame_match.dat", &data);
        let block_size = 5000;
        let max_payload = 12000;
        let mode_bit = 1u8;

        let manifest =
            crate::sender::chunker::read_file_with_block_size(&path, block_size).unwrap();
        let scan = crate::sender::chunker::scan_file(&path, block_size).unwrap();
        let total_blocks = scan.total_blocks();

        // 新路径：帧计划 + 流式构帧
        let parity =
            build_parity_shards_streaming(&path, &scan, block_size, FecParams::default()).unwrap();
        let data_plan = plan_data_frames(&scan.block_sizes, max_payload);
        let parity_plan = plan_parity_frames(
            &parity,
            1u16.wrapping_add(data_plan.len() as u16),
            constants::FEC_PARITY_SHARDS,
        );
        let new_frames = build_frames_from_plan(
            &path,
            block_size,
            &data_plan,
            &parity_plan,
            &parity,
            total_blocks,
            mode_bit,
        )
        .unwrap();

        // 旧路径：全量构帧（数据帧按块顺序合并 + 校验帧组轮转交错）
        let legacy_parity = build_parity_shards_legacy(&manifest, block_size);
        let mut legacy_frames = Vec::new();
        let mut global_seq: u16 = 1;
        let mut block_iter = manifest.blocks.iter().peekable();
        while block_iter.peek().is_some() {
            let mut merged: Vec<&BlockData> = Vec::new();
            let mut accumulated = 2usize;
            while let Some(block) = block_iter.peek() {
                let entry_size = 4 + 4 + block.data.len();
                if accumulated + entry_size > max_payload {
                    break;
                }
                accumulated += entry_size;
                merged.push(block);
                block_iter.next();
            }
            if merged.is_empty() {
                break;
            }
            legacy_frames
                .push(Frame::new_data_merged(&merged, global_seq, total_blocks, mode_bit).unwrap());
            global_seq = global_seq.wrapping_add(1);
        }
        let m = constants::FEC_PARITY_SHARDS;
        for p_idx in 0..m {
            for (g_idx, group_parity) in legacy_parity.iter().enumerate() {
                if p_idx < group_parity.len() {
                    legacy_frames.push(
                        Frame::new_parity(
                            global_seq,
                            g_idx as u16,
                            p_idx as u16,
                            total_blocks,
                            &group_parity[p_idx],
                            mode_bit,
                        )
                        .unwrap(),
                    );
                    global_seq = global_seq.wrapping_add(1);
                }
            }
        }

        assert_eq!(new_frames.len(), legacy_frames.len());
        for (a, b) in new_frames.iter().zip(legacy_frames.iter()) {
            assert_eq!(a.format_info, b.format_info, "格式信息不一致");
            assert_eq!(a.encoded_payload, b.encoded_payload, "编码载荷不一致");
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_file_plans_empty_frames() {
        let path = write_test_file("optrans_empty_stream.dat", &[]);
        let block_size = 1024;
        let scan = crate::sender::chunker::scan_file(&path, block_size).unwrap();
        assert_eq!(scan.file_size, 0);
        assert!(scan.block_sizes.is_empty());
        assert_eq!(scan.total_blocks(), 0);

        let parity =
            build_parity_shards_streaming(&path, &scan, block_size, FecParams::default()).unwrap();
        assert!(parity.groups.is_empty());
        assert!(plan_data_frames(&scan.block_sizes, 100).is_empty());
        assert!(plan_parity_frames(&parity, 1, constants::FEC_PARITY_SHARDS).is_empty());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn retransmit_scheduler_dedup_and_rate_limit() {
        let mut s = RetransmitScheduler::new();

        // 未收到报告：永不注入
        for _ in 0..100 {
            s.on_frame_sent();
            assert!(!s.inject_due());
        }

        // 首次报告：接受并去重（重复块只排一次）
        assert!(s.update_report(1, &[5, 5, 9, 9, 5, 12]));
        assert_eq!(s.pending.len(), 3);

        // 同一报告序号不重复接受，队列保持
        assert!(!s.update_report(1, &[1, 2]));
        assert_eq!(s.pending.len(), 3);

        // 注入受频率上限约束：至少等 RETRANSMIT_INJECT_EVERY 帧
        for _ in 0..(RETRANSMIT_INJECT_EVERY - 1) {
            s.on_frame_sent();
            assert!(!s.inject_due());
        }
        s.on_frame_sent();
        assert!(s.inject_due());
        assert_eq!(s.next_retransmit(), Some(5));
        // 取出后立即复位注入计数
        assert!(!s.inject_due());

        // 新报告：清空旧队列，允许再次补发仍缺失的块
        assert!(s.update_report(2, &[5, 20]));
        assert_eq!(s.next_retransmit(), Some(5));
        assert_eq!(s.next_retransmit(), Some(20));
        assert_eq!(s.next_retransmit(), None);

        // report_seq=0（尚未有反馈）不改变状态
        assert!(!s.update_report(0, &[1]));
        assert_eq!(s.next_retransmit(), None);
    }
}
