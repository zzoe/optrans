//! 接收端主循环实现
//!
//! v0.19: 流水线架构 — capture 线程 + decode 线程池 + aggregator 线程
//! capture 全速截屏，快速 decode_format_info 拿帧标识做去重预判，
//! 新帧 spawn decode 线程处理 payload，最终由 aggregator 去重排序写入。
//! v0.18: 帧位置锁定 — 首次后复用 FrameLocation，跳过全屏扫描。
//! v0.8: 高频解码错误日志增加节流。

use std::collections::HashSet;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::thread;

use log::{debug, info, warn};

use crate::common::error::{OptransError, OptransResult};
use crate::common::types::{DecodedFrame, EncodingMode, FrameLocation, FrameType, IngestResult};
use crate::decoder::decode::{
    decode_format_info, decode_format_info_with_geometry, decode_frame, decode_meta_origin_sweep,
    refine_frame_geometry, MIN_REFINE_PAYLOAD,
};
use crate::decoder::locate::{locate_frame_all_with_stats, LocateDiagnostics};
use crate::platform::{self, capture_full_screen, capture_region, capture_virtual_desktop};
use crate::receiver::collect::FrameCollector;
use crate::receiver::reassemble::FileAssembler;

/// 解码任务队列积压上限（M10 背压）：超过后暂停提交新截屏帧，
/// 防止 display loop 重绘风暴期间任务与像素缓冲堆积。
const MAX_DECODE_QUEUE: usize = 8;

/// 帧区截屏连续多少次格式信息解码失败后回退全屏（防止窗口移动后彻底失联）
const REGION_FALLBACK_FAILS: u64 = 40;

/// Phase 2 连续多少次格式信息失败后重新全屏扫描找帧。
/// 覆盖发送端窗口被拖动、远程会话分辨率变化、全屏切换等「帧位置失效」场景，
/// 否则锁定后的 loc 会被永久复用，只能重启接收端。
const RELOCK_FMT_FAILS: u64 = 100;

/// 链路质量度量：按「帧序号连续性」统计真实接收率。
///
/// 与旧 window_ok/window_total（只数成功摄入的数据块 vs 数据块+parity）
/// 不同，这里用采集端看到的 seq 缺口——它直接反映「发送端刷了多少帧、
/// 实际截到多少帧」，是速率闭环唯一可信的输入信号。
/// 采集线程写入，aggregator 每次上报时读取并清零（滑动窗口）。
#[derive(Default)]
pub struct LinkQuality {
    seen: AtomicU64,
    missed: AtomicU64,
}

impl LinkQuality {
    fn record(&self, seq: u16, prev: Option<u16>) {        match prev {
            Some(last) => {
                let delta = seq.wrapping_sub(last);
                // delta==0 重复帧不计；大跳变视为回绕/重置，只记 1 帧
                if delta == 0 {
                    return;
                }
                if delta < 1000 {
                    self.seen.fetch_add(1, Ordering::Relaxed);
                    self.missed
                        .fetch_add(delta as u64 - 1, Ordering::Relaxed);
                } else {
                    self.seen.fetch_add(1, Ordering::Relaxed);
                }
            }
            None => {
                self.seen.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// 读取并清零窗口：返回 (收到帧数, 应到帧数)
    fn take(&self) -> (u64, u64) {
        let seen = self.seen.swap(0, Ordering::Relaxed);
        let missed = self.missed.swap(0, Ordering::Relaxed);
        (seen, seen + missed)
    }

    /// 读取并清零窗口，换算成 REPORT 用的 (ok, total)（u16 截断）
    fn window(&self) -> (u16, u16) {
        let (seen, total) = self.take();
        (
            seen.min(u16::MAX as u64) as u16,
            total.min(u16::MAX as u64) as u16,
        )
    }
}

/// 执行接收操作的主入口（v0.19: 流水线架构）
///
/// `feedback`: 带外反馈配置。None = 关闭（旧行为，EOT 立即 finalize）；
/// Some = 启用闭环，EOT 后进入等待窗口接收重传。
pub fn run_receive(
    output: Option<std::path::PathBuf>,
    feedback: Option<crate::platform::feedback_channel::FeedbackConfig>,
) -> OptransResult<()> {
    info!("开始接收...");
    info!("截屏模式: 全屏（Ctrl+C 退出）");
    info!("定位模式: 全屏扫描 → 帧锁定");
    info!("流水线: capture → decode线程池 → aggregator");
    if feedback.is_some() {
        info!("带外反馈: 启用（剪贴板回报缺口 + EOT 后等待重传）");
    }
    info!("正在扫描屏幕，等待发送端信号...");

    // ── channel ──
    let (tx, rx) = mpsc::channel::<DecodedFrame>();

    // ── shared state ──
    let shared_output = output.clone();
    let done = Arc::new(AtomicBool::new(false));
    // 链路质量：采集线程写、aggregator 读（速率闭环的信号源）
    let quality = Arc::new(LinkQuality::default());

    // ── aggregator 线程 ──
    // M2: DoneGuard 保证 aggregator 无论正常返回还是 panic，done 都会被置位，
    // 否则 capture loop 会在 aggregator 消失后无限截屏。
    let done_clone = Arc::clone(&done);
    let fb_clone = feedback.clone();
    let quality_agg = Arc::clone(&quality);
    let aggregator = thread::spawn(move || {
        let _guard = DoneGuard(done_clone);
        run_aggregator(rx, shared_output, fb_clone, quality_agg)
    });

    // ── capture 循环 ──
    // feedback 模式下 EOT 后继续截屏接收重传，直到 done 置位
    let keep_after_eot = feedback.is_some();
    let result = run_capture_loop(tx, &done, keep_after_eot, &quality);

    // ── 等 aggregator 结束 ──
    match aggregator.join() {
        Ok(agg_result) => {
            result?; // propagate capture errors first
            agg_result
        }
        Err(_) => Err(OptransError::FrameDecode("aggregator 线程 panic".into())),
    }
}

/// M2: aggregator 退出守卫——无论正常返回还是 panic 展开，
/// 都将 done 置位，否则 capture loop 会在 aggregator 消失后无限截屏。
struct DoneGuard(Arc<AtomicBool>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

// ═══════════════════════════════════════════════════════════════════
//  Aggregator — 去重、排序、重组、写文件
// ═══════════════════════════════════════════════════════════════════

fn run_aggregator(
    rx: mpsc::Receiver<DecodedFrame>,
    output_path: Option<std::path::PathBuf>,
    feedback: Option<crate::platform::feedback_channel::FeedbackConfig>,
    quality: Arc<LinkQuality>,
) -> OptransResult<()> {
    use std::time::{Duration, Instant};

    let mut collector = FrameCollector::new();

    // 带外反馈：构造 reporter（session_id 在第一份 REPORT 时从 meta 派生）
    let mut reporter_opt: Option<crate::receiver::reporter::FeedbackReporter<dyn crate::platform::feedback_channel::FeedbackChannel + Send>> =
        None;
    let fb_config = feedback.clone();
    // 帧驱动周期：每 N 个新帧上报一次
    let mut frames_since_report: usize = 0;
    // 空闲心跳：无新帧也周期性回报当前缺口。
    // 发送端在「确认后才开始传输」阶段只认 REPORT 序号变化，
    // 锁定报文丢失或发送端重启时靠它自愈；传输中也能让发送端及时拿到缺口。
    let mut last_report_at = Instant::now();
    // 损坏帧计数：逐帧 warn 会刷屏，改为首次 + 每 50 帧提示一次
    let mut invalid_frames: u64 = 0;

    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            // 200ms 无新帧：若已有会话且超过心跳间隔，补发一份缺口快照
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if reporter_opt.is_some()
                    && fb_config.is_some()
                    && last_report_at.elapsed() >= Duration::from_millis(1000)
                {
                    if let Some(r) = reporter_opt.as_mut() {
                        let (ok, tot) = quality.window();
                        if let Err(e) = r.report(&collector, ok, tot) {
                            warn!("空闲心跳 REPORT 失败: {}", e);
                        }
                    }
                    last_report_at = Instant::now();
                }
                continue;
            }
            Ok(frame) => {
                match collector.ingest(frame) {
                    Ok(IngestResult::NewMeta(meta)) => {
                        if meta.fec_enabled() {
                            info!(
                                "✅ 检测到发送端！文件: {} ({} bytes, {} 块, FEC k={} m={})",
                                meta.file_name, meta.file_size, meta.total_blocks,
                                meta.fec_k, meta.fec_m
                            );
                        } else {
                            info!(
                                "✅ 检测到发送端！文件: {} ({} bytes, {} 块)",
                                meta.file_name, meta.file_size, meta.total_blocks
                            );
                        }
                        // 反馈启用：绑定 session_id 构造 reporter
                        if let (Some(cfg), Some(sid)) = (&fb_config, collector.session_id()) {
                            let ch: Box<dyn crate::platform::feedback_channel::FeedbackChannel + Send> =
                                Box::new(crate::platform::feedback_channel::ClipboardChannel::default_for_platform());
                            reporter_opt = Some(crate::receiver::reporter::FeedbackReporter::new(ch, sid));
                            let _ = cfg;
                            info!("反馈通道就绪，session_id=0x{:08X}", sid);
                            // 立即回报一次：发送端把本会话首份 REPORT 当作「已锁定」信号，
                            // 收到后停止循环重发 meta，开始发数据帧。
                            if let Some(r) = reporter_opt.as_mut() {
                                let (ok, tot) = quality.window();
                                // 锁定报文重复写一份：剪贴板载体偶发丢写，
                                // 首份丢失会让发送端一直停在「重发 meta」阶段
                                match r.report_repeated(&collector, ok, tot, 2) {
                                    Ok(()) => info!(
                                        "已回报锁定（report_seq={}），等待发送端开始发送数据",
                                        r.report_seq()
                                    ),
                                    Err(e) => warn!("回报锁定失败: {}", e),
                                }
                            }
                        }
                    }
                    Ok(IngestResult::NewBlock(idx)) => {
                        let total = collector.meta().map(|m| m.total_blocks).unwrap_or(0);
                        let received = collector.blocks_received();
                        debug!(
                            "数据块 #{}, 进度: {}/{} ({:.0}%)",
                            idx, received, total,
                            if total > 0 { received as f64 / total as f64 * 100.0 } else { 0.0 }
                        );
                        frames_since_report += 1;
                    }
                    Ok(IngestResult::NewParity(g, p)) => {
                        debug!("FEC 校验分片 组={} 序号={}", g, p);
                        frames_since_report += 1;
                    }
                    Ok(IngestResult::EotReceived) => {
                        info!("收到 EOT 信号（aggregator），进入确认窗口");
                        if reporter_opt.is_none() {
                            return finalize_transfer(collector, output_path);
                        }
                        // 闭环：先写最终缺口快照，再进入等待窗口收重传
                        let cfg = fb_config.as_ref().unwrap();
                        let missing = collector.missing_block_count();
                        info!(
                            "最终快照: 缺 {} 块 / 共 {} 块",
                            missing,
                            collector.meta().map(|m| m.total_blocks).unwrap_or(0)
                        );
                        if let Some(r) = reporter_opt.as_mut() {
                            let (ok, tot) = quality.window();
                            if let Err(e) = r.report(&collector, ok, tot) {
                                warn!("写入最终 REPORT 失败: {}", e);
                            }
                        }
                        return wait_and_finalize(
                            rx, collector, output_path, reporter_opt.as_mut(), cfg, quality,
                        );
                    }
                    // Duplicate：该块/分片早已摄入（重复截取或重传帧），幂等跳过
                    Ok(IngestResult::Duplicate) => { /* skip */ }
                    // Invalid：帧格式损坏，整帧丢弃（由 FEC 兜底）
                    Ok(IngestResult::Invalid) => {
                        invalid_frames += 1;
                        if invalid_frames == 1 || invalid_frames % 50 == 0 {
                            warn!(
                                "帧格式损坏，已累计丢弃 {} 帧（交由 FEC 恢复）",
                                invalid_frames
                            );
                        }
                    }
                    Err(e) => {
                        warn!("帧处理失败: {}", e);
                    }
                }
                // 帧驱动周期上报缺口快照
                if let Some(cfg) = &fb_config {
                    let interval = cfg.report_interval_frames.max(1);
                    if frames_since_report >= interval {
                        if let Some(r) = reporter_opt.as_mut() {
                            let (ok, tot) = quality.window();
                            match r.report(&collector, ok, tot) {
                                Ok(()) => {
                                    let q = if tot == 0 { 100 } else { (ok as u32 * 100 / tot as u32) as u8 };
                                    debug!(
                                        "REPORT 已发: 窗口 {}/{}, 质量 {}%, 缺 {} 块",
                                        ok, tot, q, collector.missing_block_count()
                                    );
                                }
                                Err(e) => warn!("写入反馈 REPORT 失败: {}", e),
                            }
                        }
                        frames_since_report = 0;
                        last_report_at = Instant::now();
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                warn!("sender 通道关闭，flush 缓冲区...");
                if collector.meta().is_none() {
                    return Err(OptransError::FrameDecode(
                        "未收到元数据帧，无法重组文件".into(),
                    ));
                }
                return finalize_transfer(collector, output_path);
            }
        }
    }
}

/// EOT 后的确认等待窗口：继续接收重传帧，直到缺口清零或超时。
///
/// 文件完整性由接收端自主判定（collector.is_complete + SHA-256），
/// 判定成功后写 DONE(OK)；超时仍有缺口则写 DONE(Fail) 并尽力 finalize。
fn wait_and_finalize(
    rx: mpsc::Receiver<DecodedFrame>,
    mut collector: FrameCollector,
    output_path: Option<std::path::PathBuf>,
    mut reporter: Option<&mut crate::receiver::reporter::FeedbackReporter<dyn crate::platform::feedback_channel::FeedbackChannel + Send>>,
    cfg: &crate::platform::feedback_channel::FeedbackConfig,
    quality: Arc<LinkQuality>,
) -> OptransResult<()> {
    use std::time::{Duration, Instant};
    // 无进展超时：只要有新块/新分片到达就顺延，适配发送端「循环发送直到 DONE」，
    // 避免大文件下一轮传输时间超过固定窗口被误判失败。
    let mut deadline = Instant::now() + Duration::from_millis(cfg.wait_timeout_ms);
    let mut last_report = Instant::now();
    let mut last_progress_log = Instant::now();
    let mut retransmitted_blocks = 0usize;
    let mut retransmitted_parity = 0usize;

    loop {
        // 判定口径与反馈一致：各 FEC 组缺口清零（含 FEC 可恢复）即视为可完成。
        // 用 is_complete()（数据块全到齐）会与 group_deficits（FEC 口径）不一致：
        // 已收分片 ≥ k 可恢复但数据块未全到齐时，缺口为空却 is_complete=false，
        // 接收端会白等到超时。
        // 启用 FEC：以 group_deficits 为准（FEC 口径）；未启用 FEC：以 is_complete 为准。
        let fec_on = collector.meta().map(|m| m.fec_enabled()).unwrap_or(false);
        let ready = if fec_on {
            collector.group_deficits().is_empty()
        } else {
            collector.is_complete()
        };
        if ready {
            info!("✅ 缺口已清零（FEC={}），文件可恢复", fec_on);
            if let Some(r) = reporter.as_deref_mut() {
                let _ = r.done(crate::common::feedback::DoneResult::Ok);
            }
            // 先做 FEC 恢复再 finalize（finalize_transfer 内部也会尝试，
            // 但这里显式恢复可让 is_complete 判断与日志一致）
            let _ = collector.try_fec_recover();
            return finalize_transfer(collector, output_path);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            warn!(
                "反馈等待窗口超时，缺口未清零（缺 {} 块，收到重传 {} 块 / {} 分片），尽力 finalize",
                collector.missing_block_count(),
                retransmitted_blocks,
                retransmitted_parity
            );
            if let Some(r) = reporter.as_deref_mut() {
                let _ = r.done(crate::common::feedback::DoneResult::Fail);
            }
            return finalize_transfer(collector, output_path);
        }

        // 周期性重发缺口快照（发送端可能重放/丢失，状态快照幂等）
        if last_report.elapsed() >= Duration::from_millis(300) {
            if let Some(r) = reporter.as_deref_mut() {
                let (ok, tot) = quality.window();
                if let Err(e) = r.report(&collector, ok, tot) {
                    warn!("等待窗口写入 REPORT 失败: {}", e);
                } else {
                    debug!(
                        "等待窗口 REPORT: 窗口 {}/{}, 缺 {} 块（已收重传 {} 块 / {} 分片）",
                        ok,
                        tot,
                        collector.missing_block_count(),
                        retransmitted_blocks,
                        retransmitted_parity
                    );
                }
            }
            last_report = Instant::now();
        }

        if last_progress_log.elapsed() >= Duration::from_secs(2) {
            info!(
                "等待中: 缺 {} 块, 剩 {:.1}s, 已收重传 {} 块 / {} 分片",
                collector.missing_block_count(),
                remaining.as_secs_f64(),
                retransmitted_blocks,
                retransmitted_parity
            );
            last_progress_log = Instant::now();
        }

        // 非阻塞收帧：重传的 parity/data 帧继续由 collector 幂等摄入
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(frame) => {
                match collector.ingest(frame) {
                    Ok(IngestResult::NewBlock(idx)) => {
                        retransmitted_blocks += 1;
                        // 有进展：顺延无进展超时
                        deadline = Instant::now() + Duration::from_millis(cfg.wait_timeout_ms);
                        debug!(
                            "重传数据块 #{} 已收到（累计 {} 块）",
                            idx, retransmitted_blocks
                        );
                    }
                    Ok(IngestResult::NewParity(g, p)) => {
                        retransmitted_parity += 1;
                        // 有进展：顺延无进展超时
                        deadline = Instant::now() + Duration::from_millis(cfg.wait_timeout_ms);
                        debug!(
                            "重传校验分片 组={} 序号={} 已收到（累计 {} 片）",
                            g, p, retransmitted_parity
                        );
                        // 每收到一个重传分片就尝试 FEC 恢复，可能直接补齐缺口
                        let _ = collector.try_fec_recover();
                    }
                    Ok(IngestResult::EotReceived) => { /* 重复 EOT，忽略 */ }
                    _ => {}
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => { /* 继续等待 */ }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                warn!("反馈等待期间通道关闭，尽力 finalize");
                if let Some(r) = reporter.as_deref_mut() {
                    let _ = r.done(crate::common::feedback::DoneResult::Fail);
                }
                return finalize_transfer(collector, output_path);
            }
        }
    }
}

/// 收到 EOT 或通道关闭后，尝试 FEC 恢复并写文件
fn finalize_transfer(
    mut collector: FrameCollector,
    output_path: Option<std::path::PathBuf>,
) -> OptransResult<()> {
    if collector.is_complete() {
        info!("所有数据块已收到，开始重组...");
        return flush_and_write(collector, output_path);
    }

    // 尝试 FEC 恢复
    let missing = collector.missing_blocks();
    info!(
        "缺失 {} 块，尝试 FEC 恢复...（已收到 {} 校验分片）",
        missing.len(),
        collector.parity_received()
    );

    match collector.try_fec_recover() {
        Ok(recovered) => {
            if collector.is_complete() {
                info!("✅ FEC 恢复成功，恢复 {} 块，开始重组...", recovered);
                flush_and_write(collector, output_path)
            } else {
                let still_missing = collector.missing_blocks();
                Err(OptransError::FrameDecode(format!(
                    "FEC 恢复后仍缺失 {} 块: {:?}，传输失败",
                    still_missing.len(),
                    still_missing
                )))
            }
        }
        Err(e) => Err(OptransError::FrameDecode(format!(
            "FEC 恢复失败: {}（缺失 {} 块）",
            e,
            missing.len()
        ))),
    }
}

fn flush_and_write(
    collector: FrameCollector,
    output_path: Option<std::path::PathBuf>,
) -> OptransResult<()> {
    let meta = collector
        .meta()
        .cloned()
        .ok_or_else(|| OptransError::FrameDecode("未收到元数据帧，无法重组文件".into()))?;
    let expected_file_size = meta.file_size;
    let blocks = collector.take_blocks();

    let total_blocks = meta.total_blocks as usize;
    if blocks.len() < total_blocks {
        let missing: Vec<u32> = (0..total_blocks as u32)
            .filter(|i| !blocks.contains_key(i))
            .collect();
        warn!("警告: 缺少 {} 个数据块，文件可能不完整", missing.len());
    }

    let path = match output_path {
        Some(p) => p,
        None => {
            info!("未指定输出文件名，使用元数据中的: {}", meta.file_name);
            std::path::PathBuf::from(&meta.file_name)
        }
    };

    let mut assembler = FileAssembler::new(meta);
    let mut indices: Vec<u32> = blocks.keys().cloned().collect();
    indices.sort();
    for idx in &indices {
        if let Some(data) = blocks.get(idx) {
            assembler.add_block(*idx, data.clone());
        }
    }
    assembler.finalize_to_file(&path)?;
    info!("文件已保存: {:?} ({} bytes)", path, expected_file_size);
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════
//  Capture 循环 — 截屏 + 快速预判 + 线程池 decode
// ═══════════════════════════════════════════════════════════════════

/// 截屏并定位帧候选。
///
/// 优先主显示器（快）；主屏无候选且存在多显示器时，回退扫描整个虚拟桌面
/// （发送端帧可能在副屏显示，如远程桌面窗口拖到副屏全屏）。
///
/// 失败时返回诊断消息（截屏/候选/验证/三角组阶段计数），由调用方节流输出，
/// 便于区分权限缺失、缩放失真、假候选挤出等不同失败原因。
fn scan_frame() -> Result<(Vec<u8>, i32, i32, Vec<(FrameLocation, LocateDiagnostics)>, bool), String> {
    let (pixels, w, h) = capture_full_screen().map_err(|e| format!("截屏失败: {}", e))?;
    let (cands, stats) = locate_frame_all_with_stats(&pixels, w, h);
    if !cands.is_empty() {
        return Ok((pixels, w, h, cands, false));
    }
    if platform::has_multiple_monitors() {
        if let Ok((vp, vw, vh)) = capture_virtual_desktop() {
            let (cands, _) = locate_frame_all_with_stats(&vp, vw, vh);
            if !cands.is_empty() {
                return Ok((vp, vw, vh, cands, true));
            }
        }
    }
    Err(format!(
        "定位失败: 三角组=0（水平候选={}, 垂直验证通过={}, ms={:.1}~{:.1}, 聚类簇数={}, 画面={}x{}）",
        stats.candidates_found, stats.candidates_verified,
        stats.ms_min, stats.ms_max, stats.ms_clusters, w, h
    ))
}

/// 候选三角是否呈现「整屏帧」特征：三个 finder 分别靠近屏幕三个角
///
/// 发送端窗口最大化时真帧几乎铺满屏幕；噪声假三角很少同时满足三个角约束。
/// 用于截图导出的触发判定与诊断日志。
fn frame_shaped_candidate<'a>(
    candidates: &'a [(FrameLocation, LocateDiagnostics)],
    w: i32,
    h: i32,
) -> Option<&'a FrameLocation> {
    let (wf, hf) = (w as f64, h as f64);
    candidates
        .iter()
        .find(|(loc, _)| {
            loc.tl.center_x < 0.2 * wf
                && loc.tl.center_y < 0.2 * hf
                && loc.tr.center_x > 0.8 * wf
                && loc.tr.center_y < 0.2 * hf
                && loc.bl.center_x < 0.2 * wf
                && loc.bl.center_y > 0.8 * hf
        })
        .map(|(loc, _)| loc)
}

/// 把截屏导出为 PGM（灰度）供离线分析
///
/// 仅当环境变量 `OPTRANS_DUMP_SCREEN` 指定路径且该文件尚不存在时写一次，
/// 避免反复覆盖。灰度即可——解码管线只依赖亮度。
fn maybe_dump_screen(pixels: &[u8], w: i32, h: i32, want: bool) {
    if !want {
        return;
    }
    let Ok(path) = std::env::var("OPTRANS_DUMP_SCREEN") else {
        return;
    };
    if path.is_empty() || std::path::Path::new(&path).exists() {
        return;
    }
    use std::io::Write;
    let Ok(mut file) = std::fs::File::create(&path) else {
        warn!("无法创建截屏导出文件: {}", path);
        return;
    };
    if write!(file, "P5\n{} {}\n255\n", w, h).is_err() {
        warn!("截屏导出失败: {}", path);
        return;
    }
    let mut row = Vec::with_capacity(w as usize);
    for y in 0..h {
        row.clear();
        for x in 0..w {
            let idx = ((y as usize * w as usize) + x as usize) * 4;
            let lum = (pixels[idx] as u32 * 299
                + pixels[idx + 1] as u32 * 587
                + pixels[idx + 2] as u32 * 114)
                / 1000;
            row.push(lum as u8);
        }
        if file.write_all(&row).is_err() {
            warn!("截屏导出失败: {}", path);
            return;
        }
    }
    warn!("截屏已导出（离线分析用）: {} ({}x{})", path, w, h);
}

/// 长时间未检测到发送端信号时输出诊断提示（节流：每 10 秒一次）
fn warn_no_signal(start: std::time::Instant, last_warn: &mut Option<std::time::Instant>, diag: &str) {
    let elapsed = start.elapsed();
    if elapsed.as_secs() < 10 {
        return;
    }
    let should_warn = match last_warn {
        Some(t) => t.elapsed().as_secs() >= 10,
        None => true,
    };
    if !should_warn {
        return;
    }
    *last_warn = Some(std::time::Instant::now());
    warn!(
        "已等待 {}s 未检测到发送端信号。[{}] 请确认: ① 发送端窗口可见且未被遮挡; \
         ② 多显示器环境下发送端帧所在屏幕在接收端可见; \
         ③ 远程桌面窗口缩放比例未导致图案严重失真",
        elapsed.as_secs(),
        diag
    );
}

/// 由帧位置推算截屏矩形（全屏图像坐标）。
///
/// Finder 中心距帧边缘约 3.5 个模块，另留 10 个模块余量吸收模块尺寸
/// 估计误差与画面微移。面积收益不足 5% 时返回 None（保持全屏，
/// 避免为几行像素引入坐标平移）。
fn frame_capture_region(
    loc: &FrameLocation,
    img_w: i32,
    img_h: i32,
) -> Option<(i32, i32, i32, i32)> {
    let ms = loc.tl.module_size;
    if !ms.is_finite() || ms <= 0.5 {
        return None;
    }
    let half = 13.5 * ms;
    let x0 = (loc.tl.center_x.min(loc.bl.center_x) - half).floor().max(0.0) as i32;
    let y0 = (loc.tl.center_y - half).floor().max(0.0) as i32;
    let x1 = (loc.tr.center_x + half).ceil().min(img_w as f64) as i32;
    let y1 = (loc.bl.center_y + half).ceil().min(img_h as f64) as i32;
    let (w, h) = (x1 - x0, y1 - y0);
    if w < 64 || h < 64 {
        return None;
    }
    let full = img_w as i64 * img_h as i64;
    if (w as i64 * h as i64) * 100 > full * 95 {
        return None;
    }
    Some((x0, y0, w, h))
}

/// 把帧位置从全屏坐标平移到裁剪图坐标
fn shift_loc(loc: &FrameLocation, dx: f64, dy: f64) -> FrameLocation {
    let mut out = loc.clone();
    for p in [&mut out.tl, &mut out.tr, &mut out.bl] {
        p.center_x -= dx;
        p.center_y -= dy;
    }
    out
}

fn run_capture_loop(
    tx: mpsc::Sender<DecodedFrame>,
    done: &AtomicBool,
    keep_after_eot: bool,
    quality: &LinkQuality,
) -> OptransResult<()> {
    let pool = threadpool::ThreadPool::new(2);

    // ═══ Phase 1: 等待 Meta 帧 → 锁定位置 ═══
    let mut meta_loc: Option<FrameLocation> = None;
    let mut use_virtual_desktop = false;
    let scan_start = std::time::Instant::now();
    let mut last_warn: Option<std::time::Instant> = None;
    let mut warned_long_wait = false;
    loop {
        if done.load(Ordering::SeqCst) {
            drop(tx);
            return Ok(());
        }

        let (pixels, img_w, img_h, candidates, is_virtual) = match scan_frame() {
            Ok(v) => v,
            Err(diag) => {
                warn_no_signal(scan_start, &mut last_warn, &diag);
                continue;
            }
        };

        let pixels_arc = Arc::new(pixels);
        let mut found = false;
        let mut fmt_ok = 0usize;
        let mut meta_seen = 0usize;
        let mut payload_fail = 0usize;
        // 原点微扫预算：每次扫描最多对 2 个 Meta 候选做微扫（49 次 RS 尝试/个）
        let mut sweep_left = 2u32;
        let mut sweep_fail = 0usize;
        let mut probes: Vec<String> = Vec::new();
        // 见到「合理 Meta 载荷长度」说明真帧就在屏上，此刻导出截图最有诊断价值
        let mut saw_plausible_meta = false;

        for (idx, (loc, _)) in candidates.iter().enumerate() {
            // 二维几何精修（v0.30）：小模块量化误差会让定位出的
            // modules_w/modules_h 漂移 ±15 模块，格式 CRC 全部失败；
            // 以格式信息 CRC 为裁决信号搜索正确几何，Meta 小载荷帧也能锁定。
            let Some((info, refined_loc)) =
                decode_format_info_with_geometry(&pixels_arc, img_w, img_h, loc)
            else {
                continue;
            };
            fmt_ok += 1;
            if info.frame_type != FrameType::Meta {
                continue;
            }
            meta_seen += 1;
            if info.payload_bytes > 0 && info.payload_bytes < 8192 {
                saw_plausible_meta = true;
            }

            let mut decoded: Option<(FrameLocation, DecodedFrame)> = None;
            match decode_frame(&pixels_arc, img_w, img_h, &refined_loc, &EncodingMode::Auto) {
                Ok(frame) if !frame.payload.is_empty() => {
                    decoded = Some((refined_loc.clone(), frame));
                }
                Ok(_) => {
                    payload_fail += 1;
                    if probes.len() < 3 {
                        probes.push(format!(
                            "#{} {}x{} pb={} => 载荷为空",
                            idx, refined_loc.modules_w, refined_loc.modules_h, info.payload_bytes
                        ));
                    }
                }
                Err(e) => {
                    payload_fail += 1;
                    if probes.len() < 3 {
                        probes.push(format!(
                            "#{} {}x{} pb={} ms={:.1} tl=({:.0},{:.0}) tr=({:.0},{:.0}) \
                             bl=({:.0},{:.0}) => {}",
                            idx,
                            refined_loc.modules_w,
                            refined_loc.modules_h,
                            info.payload_bytes,
                            loc.tl.module_size,
                            loc.tl.center_x,
                            loc.tl.center_y,
                            loc.tr.center_x,
                            loc.tr.center_y,
                            loc.bl.center_x,
                            loc.bl.center_y,
                            e
                        ));
                    }
                    // 兜底：格式 CRC 通过但载荷全错，通常是采样原点（TL 中心）
                    // 偏半个模块——格式区锚定 BL 不受影响，数据区从顶部起算则全错。
                    // 以载荷 RS 校验裁决做小步平移搜索。
                    if sweep_left > 0 && info.payload_bytes > 0 && info.payload_bytes < 8192 {
                        sweep_left -= 1;
                        if let Some((swept_loc, frame)) =
                            decode_meta_origin_sweep(&pixels_arc, img_w, img_h, &refined_loc, &info)
                        {
                            info!(
                                "✓ 采样原点微调成功 (dx={:.1}px, dy={:.1}px)",
                                swept_loc.tl.center_x - refined_loc.tl.center_x,
                                swept_loc.tl.center_y - refined_loc.tl.center_y
                            );
                            decoded = Some((swept_loc, frame));
                        } else {
                            sweep_fail += 1;
                        }
                    }
                }
            }

            let Some((final_loc, frame)) = decoded else {
                continue;
            };

            if final_loc.modules_w != loc.modules_w || final_loc.modules_h != loc.modules_h {
                info!(
                    "几何精修: {}x{} → {}x{}（模块尺寸量化误差修正）",
                    loc.modules_w, loc.modules_h, final_loc.modules_w, final_loc.modules_h
                );
            }
            info!("编码模式: {:?}", frame.encoding_mode);
            let _ = tx.send(frame);
            meta_loc = Some(final_loc);
            use_virtual_desktop = is_virtual;
            found = true;
            break;
        }
        if found {
            info!("✓ Meta 帧解析成功，位置已锁定");
            break;
        }
        // 有候选但解码失败：输出各阶段计数+候选详情（节流），不再静默重试。
        // 导出时机：屏上出现整屏帧形状、见到合理载荷长度，或等待 25s 兜底。
        let corner_frame = frame_shaped_candidate(&candidates, img_w, img_h);
        let want_dump = saw_plausible_meta
            || corner_frame.is_some()
            || scan_start.elapsed().as_secs() >= 25;
        maybe_dump_screen(&pixels_arc, img_w, img_h, want_dump);
        let mut diag = format!(
            "Meta 解码失败: 三角候选={}{}, 格式CRC通过={}, 其中Meta={}, 载荷校验失败={}, 原点微扫失败={}",
            candidates.len(),
            if candidates.len() >= crate::decoder::locate::MAX_CANDIDATES {
                "(已截断)"
            } else {
                ""
            },
            fmt_ok,
            meta_seen,
            payload_fail,
            sweep_fail
        );
        if !probes.is_empty() {
            diag.push_str(" | ");
            diag.push_str(&probes.join(" | "));
        }
        // 帧形候选（贴着三个角的大三角）单独诊断：它的格式解码结果决定
        // 是「格式区采样偏」还是「真帧根本不在候选列表里」
        if let Some(cf) = corner_frame {
            let desc = match decode_format_info(&pixels_arc, img_w, img_h, cf) {
                Ok(i) => format!(
                    "{:?} seq={} pb={}",
                    i.frame_type, i.frame_sequence, i.payload_bytes
                ),
                Err(e) => e.to_string(),
            };
            diag.push_str(&format!(
                " | 帧形候选 {}x{} ms={:.2} tl=({:.0},{:.0}) tr=({:.0},{:.0}) bl=({:.0},{:.0}) 格式=> {}",
                cf.modules_w,
                cf.modules_h,
                cf.tl.module_size,
                cf.tl.center_x,
                cf.tl.center_y,
                cf.tr.center_x,
                cf.tr.center_y,
                cf.bl.center_x,
                cf.bl.center_y,
                desc
            ));
        }
        // 面积最大的前 5 个候选几何：真帧三角若在列表里却解不出，多半是 ms
        // 被边缘噪声污染（采样网格整体漂移，几何搜索只调 modules_w 救不回来）；
        // 真帧三角若根本不在列表里，则是候选被截断或 finder 验证失败。
        let top: Vec<String> = candidates
            .iter()
            .take(5)
            .map(|(l, _)| {
                format!(
                    "{}x{} ms={:.2} tl=({:.0},{:.0}) tr=({:.0},{:.0}) bl=({:.0},{:.0})",
                    l.modules_w,
                    l.modules_h,
                    l.tl.module_size,
                    l.tl.center_x,
                    l.tl.center_y,
                    l.tr.center_x,
                    l.tr.center_y,
                    l.bl.center_x,
                    l.bl.center_y
                )
            })
            .collect();
        if !top.is_empty() {
            diag.push_str(&format!(" | 前{}候选: {}", top.len(), top.join(" ; ")));
        }
        warn_no_signal(scan_start, &mut last_warn, &diag);
        // 无人值守场景下明确提示一次长时间空转（仍继续扫描，Ctrl+C 退出）
        if !warned_long_wait && scan_start.elapsed().as_secs() >= 600 {
            warned_long_wait = true;
            warn!("已等待 10 分钟仍未检测到发送端信号，仍在持续扫描（Ctrl+C 退出）");
        }
    }
    let mut loc = meta_loc.unwrap();
    // 帧几何一次性输出：模块尺寸决定灰度采样窗口，也决定灰度级数能开到多少，
    // 是现场判断「为什么某一级解不出」的第一手数据
    let module_size = crate::decoder::extract::mean_module_size(&loc);
    info!(
        "帧几何: {}x{} 模块，模块尺寸 {:.2}px，灰度采样窗口 {}x{}",
        loc.modules_w,
        loc.modules_h,
        module_size,
        crate::decoder::extract::gray_sample_window(module_size),
        crate::decoder::extract::gray_sample_window(module_size)
    );
    if use_virtual_desktop {
        info!("发送端帧位于非主显示器，切换为虚拟桌面截屏");
    }

    // ═══ Phase 2: 捕获数据帧 + FEC 校验帧 + EOT ═══
    // last_seq: 上一次截屏看到的非 Meta 帧序号（用于检测漏帧）
    //   - meta(seq=0) 之后第一个帧 seq=1
    //   - 同一帧重复截到（seq 相同）→ 正常，跳过
    //   - seq > last + 1 → 中间有帧未截到 → 漏帧告警
    let mut last_seq: Option<u16> = None;
    // EOT 去重：发送端 EOT 驻留期间持续显示同一帧，采集循环会反复截到它。
    // 只处理首次 EOT（join 线程池 + 灌 EOT 进 channel），后续直接跳过。
    let mut eot_seen = false;
    // 发送端帧周期的估计值（新 seq 到达间隔的 EMA，ms）。用于同帧重复截图的节流：
    // 实测 671 帧被截 2500 次（3.7×），截屏占空比 79%，多出来的全是同一帧的空转。
    let mut est_interval_ms: u64 = 0;
    let mut last_new_seq_at: Option<std::time::Instant> = None;
    // 几何精修只做一次：格式信息锚定帧底部，其 CRC 对 modules_h 量化误差
    // 几乎不敏感，定位出的 modules_h 可能偏 ±10+ 模块；首个大载荷数据帧
    // 用严格 RS 解码裁决修正，后续所有帧复用正确位置。
    let mut geometry_refined = false;
    // 帧区裁剪：几何精修完成后只截屏帧所在区域（虚拟桌面/多显示器不裁剪）。
    // loc 始终保存全屏坐标，裁剪时按偏移量派生局部坐标。
    let mut region: Option<(i32, i32, i32, i32)> = None;
    let mut region_fmt_fail: u64 = 0;
    // 连续格式信息失败计数：达到阈值后重新扫描锁定帧位置（自愈窗口移动）
    let mut fmt_fail_streak: u64 = 0;
    // 截屏耗时统计：发送端帧间隔 100ms，捕获慢于 100ms 就会结构性漏帧，
    // 而漏帧率直接决定 FEC 冗余能否压缩。现场只看「跳过 N 帧」无法区分
    // 是链路丢帧还是自身截屏拖慢，故每 25 帧报一次均值/峰值。
    let mut cap_count: u64 = 0;
    let mut cap_total: u64 = 0;
    let mut cap_max: u64 = 0;
    let mut fmt_fail: u64 = 0;
    // 同一 seq 一旦解码成功，后续重复截图不再提交解码。
    // 撕裂/残缺的截图本来就会被 collector 丢弃（不占位），所以跳过它们不影响
    // 成功率；省下的是重复帧占用的解码算力（实测约一半截图是同一帧）。
    let decoded_seqs: Arc<Mutex<HashSet<u16>>> = Arc::new(Mutex::new(HashSet::new()));
    // 同一 seq 仍在解码队列/线程中时不再重复提交。
    // 解码成功才会进入 decoded_seqs，而一次解码耗时通常大于截图间隔，
    // 不记在途会让同一帧被并行解 2~3 次（重复的整帧提取 + RS）。
    let inflight_seqs: Arc<Mutex<HashSet<u16>>> = Arc::new(Mutex::new(HashSet::new()));
    loop {
        if done.load(Ordering::SeqCst) {
            drop(tx);
            return Ok(());
        }

        let cap_start = std::time::Instant::now();
        let captured = match region {
            Some((rx, ry, rw, rh)) => capture_region(rx, ry, rw, rh),
            None if use_virtual_desktop => capture_virtual_desktop(),
            None => capture_full_screen(),
        };
        let (pixels, img_w, img_h) = match captured {
            Ok(r) => r,
            Err(e) => {
                // 帧区截屏失败则退回全屏，保证不影响后续接收
                if region.take().is_some() {
                    warn!("帧区截屏失败: {}，回退全屏截屏", e);
                } else {
                    warn!("截屏失败: {}，重试...", e);
                }
                continue;
            }
        };
        let cap_ms = cap_start.elapsed().as_millis() as u64;
        cap_count += 1;
        cap_total += cap_ms;
        cap_max = cap_max.max(cap_ms);
        if cap_count.is_multiple_of(100) {
            info!(
                "截屏耗时: 平均 {}ms，最大 {}ms（{} 次，画面 {}x{}，格式信息失败 {}/{}）",
                cap_total / cap_count,
                cap_max,
                cap_count,
                img_w,
                img_h,
                fmt_fail,
                cap_count
            );
        }

        // 本张截图的帧位置：裁剪后需平移到裁剪图坐标
        let loc_img = match region {
            Some((rx, ry, _, _)) => shift_loc(&loc, rx as f64, ry as f64),
            None => loc.clone(),
        };
        let info = match decode_format_info(&pixels, img_w, img_h, &loc_img) {
            Ok(i) => {
                region_fmt_fail = 0;
                fmt_fail_streak = 0;
                i
            }
            Err(_) => {
                fmt_fail += 1;
                fmt_fail_streak += 1;
                if region.is_some() {
                    region_fmt_fail += 1;
                    if region_fmt_fail >= REGION_FALLBACK_FAILS {
                        warn!(
                            "帧区截屏连续 {} 次格式信息失败，回退全屏截屏",
                            region_fmt_fail
                        );
                        region = None;
                        region_fmt_fail = 0;
                    }
                }
                // 全屏也连续失败：帧可能已移动/分辨率变化，重新扫描定位
                if region.is_none() && fmt_fail_streak >= RELOCK_FMT_FAILS {
                    fmt_fail_streak = 0;
                    match scan_frame() {
                        Ok((sp, sw, sh, cands, is_virtual)) => {
                            // 与首次锁定一致：用几何精修后的位置，避免小模块量化误差
                            // 让重锁定后的 modules_w/modules_h 仍带 ±15 模块漂移。
                            let found = cands.iter().find_map(|(cand, _)| {
                                decode_format_info_with_geometry(&sp, sw, sh, cand)
                                    .map(|(_info, refined)| refined)
                            });
                            match found {
                                Some(new_loc) => {
                                    info!(
                                        "重新锁定帧位置: {}x{} 模块（原 {}x{}），继续接收",
                                        new_loc.modules_w,
                                        new_loc.modules_h,
                                        loc.modules_w,
                                        loc.modules_h
                                    );
                                    loc = new_loc;
                                    use_virtual_desktop = is_virtual;
                                    geometry_refined = false;
                                }
                                None => warn!(
                                    "连续 {} 次未识别到帧，重新扫描也未找到可解码候选",
                                    RELOCK_FMT_FAILS
                                ),
                            }
                        }
                        Err(e) => warn!("重新扫描帧位置失败: {}", e),
                    }
                }
                continue;
            }
        };

        // 帧序号连续性检测（在 capture loop 中，不受线程池并发影响）
        // 对 Data、FecParity、EOT 帧均做检测
        //
        // 注意（M5）：重复帧不再跳过——首次截到的帧可能在线程池解码失败，
        // 若按 seq 去重跳过后续重复截取，该帧将永久丢失。
        // 重复帧照常送入解码，由 collector 的块级 first-write-wins 幂等去重。
        // last_seq 仅用于漏帧告警。
        if info.frame_type == FrameType::Data
            || info.frame_type == FrameType::FecParity
            || info.frame_type == FrameType::EOT
        {
            let seq = info.frame_sequence;
            // 链路质量：用「上一次看到的 seq」算连续性，须在更新 last_seq 前记录
            quality.record(seq, last_seq);
            let now_at = std::time::Instant::now();
            let is_repeat = last_seq == Some(seq);
            if !is_repeat {
                // 估计发送端帧周期（相邻新 seq 间隔的 EMA）
                if let Some(t) = last_new_seq_at {
                    let dt = now_at.duration_since(t).as_millis() as u64;
                    if (20..=3000).contains(&dt) {
                        est_interval_ms = if est_interval_ms == 0 {
                            dt
                        } else {
                            (est_interval_ms * 3 + dt) / 4
                        };
                    }
                }
                last_new_seq_at = Some(now_at);
                if let Some(last) = last_seq {
                    if seq > last.wrapping_add(1) {
                        // 中间有帧未截到 → 漏帧
                        let missed = last.wrapping_add(1);
                        warn!(
                            "⚠ 漏帧检测: 期望 seq={}，实际截到 seq={}（跳过 {} 帧）",
                            missed,
                            seq,
                            seq.wrapping_sub(missed)
                        );
                    }
                }
                last_seq = Some(seq);
            }
            // 同一帧被重复截到：按估计周期睡 1/4（上限 40ms），把 3.7× 空转降到 ~2×。
            // 重复截图本身是必要的（首次可能撕裂），只是不必这么密。
            if is_repeat && est_interval_ms > 0 {
                let nap = (est_interval_ms / 4).min(40);
                if nap > 0 {
                    thread::sleep(std::time::Duration::from_millis(nap));
                }
            }
        }

        match info.frame_type {
            FrameType::EOT => {
                // EOT 去重：发送端在 EOT 驻留期间持续显示同一帧，采集循环会
                // 反复截到它。每帧都 pool.join() + 灌一条 EOT 进 channel 毫无
                // 意义（式样上百次的刷屏日志即由此而来），只需处理首次。
                if eot_seen {
                    continue;
                }
                eot_seen = true;
                info!("收到 EOT 信号（采集端），停止接收新数据帧");
                // M1: EOT 前 join 线程池，确保所有 in-flight 解码帧先进入 channel，
                // 避免 EOT 先于数据帧送达 aggregator 提前收尾。
                // threadpool 无 Drop 实现，不 join 的任务会随 worker 分离而丢失。
                pool.join();
                // M2: 发送失败说明 aggregator 已退出，静默结束即可
                let _ = tx.send(DecodedFrame {
                    frame_type: FrameType::EOT,
                    frame_sequence: info.frame_sequence,
                    block_index: 0,
                    total_blocks: 0,
                    payload: Vec::new(),
                    encoding_mode: EncodingMode::Binary,
                });
                if !keep_after_eot {
                    drop(tx);
                    return Ok(());
                }
                // 闭环：EOT 后继续截屏接收重传帧。此处不 drop tx、不 return，
                // 由 done（aggregator 收口时 DoneGuard 置位）终止循环。
                info!("反馈模式：EOT 后继续截屏，等待重传帧（最多到等待窗口超时）...");
                // 重置漏帧跟踪：重传帧 seq 可能回绕或不连续，避免误报告警
                last_seq = None;
                continue;
            }
            FrameType::Data | FrameType::FecParity => {
                // 该 seq 已成功解出或仍在解码中 → 重复截图不再占用解码线程池
                let blocked = decoded_seqs
                    .lock()
                    .map(|s| s.contains(&info.frame_sequence))
                    .unwrap_or(false)
                    || inflight_seqs
                        .lock()
                        .map(|s| s.contains(&info.frame_sequence))
                        .unwrap_or(false);
                if blocked {
                    continue;
                }
                // 首个大载荷数据帧：几何精修（一次性修正 modules_h）
                // 小载荷帧采样漂移不足，无法裁决，跳过并保留精修机会
                if !geometry_refined
                    && info.frame_type == FrameType::Data
                    && info.payload_bytes >= MIN_REFINE_PAYLOAD
                {
                    geometry_refined = true;
                    if let Some(refined) = refine_frame_geometry(
                        &pixels, img_w, img_h, &loc_img, &info, &EncodingMode::Auto,
                    ) {
                        if refined.modules_h != loc.modules_h {
                            info!(
                                "几何精修: modules_h {} → {}（非整数缩放修正）",
                                loc.modules_h, refined.modules_h
                            );
                            loc = refined;
                        }
                    }
                    // 几何精确后启用帧区截屏（虚拟桌面可能跨屏，不裁剪）
                    if !use_virtual_desktop && region.is_none() {
                        region = frame_capture_region(&loc, img_w, img_h);
                        if let Some((rx, ry, rw, rh)) = region {
                            info!(
                                "帧区截屏: ({}, {}) {}x{}，占全屏 {:.0}%",
                                rx,
                                ry,
                                rw,
                                rh,
                                rw as f64 * rh as f64 * 100.0 / (img_w as f64 * img_h as f64)
                            );
                        }
                    }
                }
                let pixels_arc = Arc::new(pixels);
                let tx_c = tx.clone();
                // 精修后 loc 可能已更新，这里按当前区域重新派生局部坐标
                let lloc = match region {
                    Some((rx, ry, _, _)) => shift_loc(&loc, rx as f64, ry as f64),
                    None => loc.clone(),
                };
                let seq_c = Arc::clone(&decoded_seqs);
                let inflight_c = Arc::clone(&inflight_seqs);
                let seq = info.frame_sequence;
                if let Ok(mut s) = inflight_seqs.lock() {
                    s.insert(seq);
                }
                // M10: 背压——解码队列积压时暂停提交新任务，
                // 防止 display loop 风暴期间任务与像素缓冲堆积。
                while pool.queued_count() > MAX_DECODE_QUEUE {
                    if done.load(Ordering::SeqCst) {
                        drop(tx);
                        return Ok(());
                    }
                    thread::sleep(std::time::Duration::from_millis(10));
                }
                pool.execute(move || {
                    let result =
                        decode_frame(&pixels_arc, img_w, img_h, &lloc, &EncodingMode::Auto);
                    // 无论成败都移出在途集合：失败时允许下一张截图重试
                    if let Ok(mut s) = inflight_c.lock() {
                        s.remove(&seq);
                    }
                    if let Ok(frame) = result {
                        if !frame.payload.is_empty() {
                            if let Ok(mut set) = seq_c.lock() {
                                set.insert(frame.frame_sequence);
                            }
                            // M2: 发送失败说明 aggregator 已退出，直接结束本任务
                            let _ = tx_c.send(frame);
                        }
                    }
                });
            }
            _ => {}
        }
    }
}
