//! 0.29 接收端：截屏 → 定位 → 解码 → 反馈 → 收集 → 落盘
//!
//! 单线程轮询循环。收到握手后持续回 READY；探测阶段统计 tile CRC 并回 STAT；
//! 提交后按卷建立 RaptorQ 收集器，每完成一个源块立即写盘并更新续传进度。

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use log::{info, warn};

use crate::common::error::{OptransError, OptransResult};
use crate::common::raptor;
use crate::platform::feedback_channel::{ClipboardChannel, FeedbackChannel};
use crate::platform::{self};
use crate::protocol::PROBE_VOLUME_ID;
use crate::protocol::collector::VolumeCollector;
use crate::protocol::decode::{DecodedData, decode_control, decode_data};
use crate::protocol::feedback::{self, FbMessage};
use crate::protocol::frame::{ControlFrame, Phase};
use crate::protocol::meta::{Announce, Commit, Handshake, Probe};
use crate::protocol::probe::Params;
use crate::protocol::resume::{ResumeState, VolumeProgress, pick_free_output};
use crate::protocol::session::STALL_TIMEOUT_MS;
use crate::protocol::volume::{VolumeInfo, hash_file, plan_volumes, write_range};

/// 调试用：数据阶段首次解码失败时保存原始截屏（`OPTRANS_DUMP_FAIL=路径`）
static FAIL_DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn dump_failure_screen_once(pixels: &[u8], w: i32, h: i32) {
    use std::sync::atomic::Ordering;
    if FAIL_DUMPED.load(Ordering::Relaxed) {
        return;
    }
    let Ok(path) = std::env::var("OPTRANS_DUMP_FAIL") else {
        return;
    };
    if path.is_empty() || FAIL_DUMPED.swap(true, Ordering::Relaxed) {
        return;
    }
    match fs::write(&path, pixels) {
        Ok(()) => warn!("已保存解码失败截屏: {}（{}x{} RGBA）", path, w, h),
        Err(e) => warn!("保存失败截屏 {} 失败: {}", path, e),
    }
}

/// 接收端选项
#[derive(Debug, Clone)]
pub struct ReceiveOptions {
    pub output: Option<PathBuf>,
    pub module_pixels: Option<u32>,
    pub gray_levels: Option<u32>,
    pub symbol_size: Option<u16>,
    pub volume_size: Option<u64>,
    pub resume: bool,
    pub feedback: bool,
    pub report_interval: u16,
    pub timeout_ms: u64,
    pub poll_interval_ms: u64,
    pub udp: Option<String>,
}

impl Default for ReceiveOptions {
    fn default() -> Self {
        Self {
            output: None,
            module_pixels: None,
            gray_levels: None,
            symbol_size: None,
            volume_size: None,
            resume: true,
            feedback: true,
            report_interval: 8,
            timeout_ms: STALL_TIMEOUT_MS,
            poll_interval_ms: 30,
            udp: None,
        }
    }
}

/// 探测中的统计
struct ProbeState {
    probe: Probe,
    valid: u16,
    total: u16,
    frames_left: u16,
    start: Instant,
    last_hist: [u8; 8],
}

struct Receiver {
    opts: ReceiveOptions,
    channel: Option<ClipboardChannel>,
    handshake: Option<Handshake>,
    volumes: Vec<VolumeInfo>,
    resume: Option<ResumeState>,
    output: Option<PathBuf>,
    part: Option<PathBuf>,
    file: Option<File>,
    collector: Option<VolumeCollector>,
    commit: Option<Commit>,
    probe: Option<ProbeState>,
    report_seq: u16,
    frames_since_report: u16,
    window_valid: u16,
    window_total: u16,
    window_start: Instant,
    last_progress: Instant,
    last_ready: Instant,
    last_diag: Instant,
    blocks_since_save: u32,
    last_save: Instant,
    done: bool,
}

impl Receiver {
    fn new(opts: ReceiveOptions) -> Self {
        let channel = if opts.feedback {
            Some(platform::feedback_channel())
        } else {
            None
        };
        let now = Instant::now();
        Self {
            opts,
            channel,
            handshake: None,
            volumes: Vec::new(),
            resume: None,
            output: None,
            part: None,
            file: None,
            collector: None,
            commit: None,
            probe: None,
            report_seq: 0,
            frames_since_report: 0,
            window_valid: 0,
            window_total: 0,
            window_start: now,
            last_progress: now,
            last_ready: now,
            last_diag: now,
            blocks_since_save: 0,
            last_save: now,
            done: false,
        }
    }

    // ─── 主循环 ───

    fn tick(&mut self) -> OptransResult<()> {
        if self.done {
            return Ok(());
        }
        // 无进展超时：仅在数据阶段生效（握手阶段可以一直等）
        if self.commit.is_some()
            && self.opts.timeout_ms > 0
            && self.last_progress.elapsed() > Duration::from_millis(self.opts.timeout_ms)
        {
            warn!("数据阶段无进展超过 {}ms，上报失败", self.opts.timeout_ms);
            self.send_done(
                false,
                self.commit.as_ref().map(|c| c.volume_id).unwrap_or(0),
            );
            self.done = true;
            return Err(OptransError::TransferTimeout(format!(
                "接收端 {}ms 内没有收到有效数据",
                self.opts.timeout_ms
            )));
        }
        match platform::capture_full_screen() {
            Ok((pixels, w, h)) => self.process_frame(&pixels, w, h)?,
            Err(e) => warn!("截屏失败: {}", e),
        }
        Ok(())
    }

    fn process_frame(&mut self, pixels: &[u8], w: i32, h: i32) -> OptransResult<()> {
        let locs = crate::decoder::locate::locate_frame_all_with_diag(pixels, w, h);
        let mut diag_tried: Vec<String> = Vec::new();
        let mut diag_data: Option<String> = None;
        for (loc, _) in locs.iter().take(8) {
            // 控制帧优先（不受数据参数影响）
            match decode_control(pixels, w, h, loc) {
                Ok(cf) => {
                    self.handle_control(&cf)?;
                    return Ok(());
                }
                Err(e) => {
                    if diag_tried.len() < 3 {
                        diag_tried.push(format!(
                            "w={} h={} ms={:.1}: {}",
                            loc.modules_w, loc.modules_h, loc.tl.module_size, e
                        ));
                    }
                }
            }
            // 数据帧：参数来自探测公告或提交
            if let Some((levels, symbol_wire)) = self.decode_params() {
                match decode_data(pixels, w, h, loc, levels, symbol_wire) {
                    Ok(d) if !d.tiles.is_empty() => {
                        self.handle_data(&d)?;
                        return Ok(());
                    }
                    Ok(d) => {
                        if diag_data.is_none() {
                            diag_data = Some(format!(
                                "w={} h={} ms={:.1}: 数据帧 0 个有效 tile（坏 CRC {} 个）",
                                loc.modules_w, loc.modules_h, loc.tl.module_size, d.bad_tiles
                            ));
                        }
                    }
                    Err(e) => {
                        if diag_data.is_none() {
                            diag_data = Some(format!(
                                "w={} h={} ms={:.1}: {}",
                                loc.modules_w, loc.modules_h, loc.tl.module_size, e
                            ));
                        }
                    }
                }
            }
        }
        if (self.commit.is_some() || self.probe.is_some()) && diag_data.is_some() {
            dump_failure_screen_once(pixels, w, h);
        }
        // 等待期间的诊断（每 2s 一条），帮助区分「画面里没定位到候选」与「找到候选但解码失败」
        if self.last_diag.elapsed() > Duration::from_millis(2000) {
            self.last_diag = Instant::now();
            let data_phase = self.commit.is_some() || self.probe.is_some();
            let label = if data_phase {
                "数据阶段"
            } else {
                "等待握手页"
            };
            if locs.is_empty() {
                if data_phase {
                    info!("{}：截屏 {}x{} 未找到 finder 候选", label, w, h);
                } else {
                    info!(
                        "{}：截屏 {}x{} 未找到 finder 候选（请确认发送端握手页完整显示在屏幕上）",
                        label, w, h
                    );
                }
            } else {
                let detail = if data_phase {
                    diag_data.clone().unwrap_or_else(|| diag_tried.join(" | "))
                } else {
                    diag_tried.join(" | ")
                };
                info!(
                    "{}：截屏 {}x{}，候选 {} 个；{}",
                    label,
                    w,
                    h,
                    locs.len(),
                    detail
                );
            }
        }
        // 空闲时补发 READY（发送端可能仍在握手页循环）。
        // 探测期间不要写剪贴板，否则会覆盖 STAT 报文导致探测失败。
        if self.commit.is_none()
            && self.probe.is_none()
            && self.handshake.is_some()
            && self.last_ready.elapsed() > Duration::from_millis(500)
        {
            self.send_ready();
        }
        Ok(())
    }

    fn decode_params(&self) -> Option<(u32, usize)> {
        if let Some(p) = &self.probe {
            let levels = self.opts.gray_levels.unwrap_or(p.probe.gray_levels as u32);
            let wire = self
                .opts
                .symbol_size
                .map(|s| s as usize + 4)
                .unwrap_or(p.probe.tile_size as usize);
            return Some((levels, wire));
        }
        if let Some(c) = &self.commit {
            let levels = self.opts.gray_levels.unwrap_or(c.gray_levels as u32);
            let symbol = self.opts.symbol_size.unwrap_or(c.symbol_size);
            return Some((levels, symbol as usize + 4));
        }
        None
    }

    // ─── 控制帧 ───

    fn handle_control(&mut self, cf: &ControlFrame) -> OptransResult<()> {
        match cf.phase {
            Phase::Handshake => {
                let h = Handshake::decode(&cf.body)?;
                self.on_handshake(h);
            }
            Phase::Probe => {
                let p = Probe::decode(&cf.body)?;
                self.on_probe(p);
            }
            Phase::Commit => {
                let c = Commit::decode(&cf.body)?;
                self.on_commit(c)?;
            }
            Phase::Announce => {
                if let Ok(a) = Announce::decode(&cf.body) {
                    info!(
                        "公告：下一组参数 {}px / {} 级 / 颜色 {}（生效帧 {}）",
                        a.module_pixels, a.gray_levels, a.color, a.effective_seq
                    );
                }
            }
            Phase::PassEnd => info!("发送端标记本卷结束"),
        }
        Ok(())
    }

    fn on_handshake(&mut self, h: Handshake) {
        let same_session = self
            .handshake
            .as_ref()
            .map(|old| old.session_tag == h.session_tag && old.file_hash == h.file_hash)
            .unwrap_or(false);

        if !same_session {
            info!(
                "握手：文件 {}（{} 字节，wire {} 字节，{} 卷，zstd={}）",
                h.file_name, h.file_size, h.wire_size, h.volume_count, h.zstd_used
            );
            self.close_output();
            self.handshake = Some(h.clone());
            self.commit = None;
            self.collector = None;
            self.probe = None;
            match self.prepare_output(&h) {
                Ok(()) => {}
                Err(e) => {
                    warn!("准备输出失败: {}", e);
                }
            }
        }
        self.last_progress = Instant::now();
        self.send_ready();
        self.last_ready = Instant::now();
    }

    fn on_probe(&mut self, p: Probe) {
        info!(
            "探测 #{}：{}px / {} 级，{} 帧，符号 {} 字节",
            p.probe_id, p.module_pixels, p.gray_levels, p.tile_count, p.tile_size
        );
        self.probe = Some(ProbeState {
            probe: p,
            valid: 0,
            total: 0,
            frames_left: p.tile_count,
            start: Instant::now(),
            last_hist: [0u8; 8],
        });
    }

    fn on_commit(&mut self, c: Commit) -> OptransResult<()> {
        let Some(h) = self.handshake.clone() else {
            warn!("收到 COMMIT 但尚无握手，忽略");
            return Ok(());
        };
        if c.symbol_size != h.symbol_size && self.opts.symbol_size.is_none() {
            warn!(
                "COMMIT 符号大小 {} 与握手 {} 不一致，按握手值解码",
                c.symbol_size, h.symbol_size
            );
        }
        if c.volume_id >= h.volume_count {
            warn!("COMMIT 卷号越界: {} / {}", c.volume_id, h.volume_count);
            return Ok(());
        }
        let vol = self.volumes.get(c.volume_id as usize).copied();
        let Some(vol) = vol else {
            warn!("COMMIT 卷号无规划: {}", c.volume_id);
            return Ok(());
        };
        if c.wire_len != vol.len {
            warn!(
                "COMMIT 卷长度 {} 与规划 {} 不一致，按 COMMIT 处理",
                c.wire_len, vol.len
            );
        }
        self.ensure_part_file(vol.len.max(c.wire_len))?;

        let symbol = self.opts.symbol_size.unwrap_or(c.symbol_size);
        let reuse = self
            .collector
            .as_ref()
            .map(|col| {
                col.volume_id() == c.volume_id
                    && col.symbol_size() == symbol
                    && col.oti().transfer_length() == c.wire_len
            })
            .unwrap_or(false);
        if !reuse {
            let mut col = VolumeCollector::new(c.wire_len, symbol, c.volume_id);
            // 续传：已完成块直接跳过（数据已在 part 文件中）
            if let Some(st) = self.resume.as_ref() {
                if let Some(vp) = st.volumes.get(c.volume_id as usize) {
                    for b in 0..vp.block_count {
                        if vp.is_completed(b) {
                            col.seed_complete(b);
                        }
                    }
                }
            }
            info!(
                "提交：卷 {}/{}，{} 字节，{} 个源块，符号 {} 字节，参数 {}px/{} 级，已完成 {}/{}",
                c.volume_id + 1,
                h.volume_count,
                c.wire_len,
                col.block_count(),
                symbol,
                c.module_pixels,
                c.gray_levels,
                col.completed_count(),
                col.block_count()
            );
            self.collector = Some(col);
        }
        self.probe = None;
        self.commit = Some(c.clone());
        self.last_progress = Instant::now();
        self.window_start = Instant::now();
        self.window_valid = 0;
        self.window_total = 0;
        self.frames_since_report = 0;
        self.send_ack(c.commit_seq);
        Ok(())
    }

    // ─── 数据帧 ───

    fn handle_data(&mut self, d: &DecodedData) -> OptransResult<()> {
        if self.probe.is_some() {
            let finished = {
                let ps = self.probe.as_mut().expect("probe checked");
                ps.total = ps.total.saturating_add(d.total_tiles());
                ps.valid = ps.valid.saturating_add(d.tiles.len() as u16);
                ps.last_hist = d.gray_hist;
                ps.frames_left = ps.frames_left.saturating_sub(1);
                if ps.frames_left == 0 {
                    Some(FbMessage::Stat {
                        probe_id: ps.probe.probe_id,
                        param_fingerprint: Params::new(
                            ps.probe.module_pixels,
                            ps.probe.gray_levels,
                        )
                        .fingerprint(),
                        tile_total: ps.total,
                        tile_valid: ps.valid,
                        crc_fail: ps.total.saturating_sub(ps.valid),
                        elapsed_ms: ps.start.elapsed().as_millis().min(u16::MAX as u128) as u16,
                        gray_hist: ps.last_hist,
                    })
                } else {
                    None
                }
            };
            if let Some(msg) = finished {
                self.probe = None;
                self.send_msg_repeated(&msg, 3);
            }
            return Ok(());
        }

        let Some(commit) = self.commit.clone() else {
            return Ok(());
        };
        let Some(h) = self.handshake.clone() else {
            return Ok(());
        };
        let Some(mut collector) = self.collector.take() else {
            return Ok(());
        };

        let wire = self.opts.symbol_size.unwrap_or(commit.symbol_size) as usize + 4;
        let mut newly_completed = Vec::new();
        let mut valid_tiles = 0u16;
        for tile in &d.tiles {
            if tile.session_tag != h.session_tag {
                continue;
            }
            if tile.volume_id == PROBE_VOLUME_ID {
                continue;
            }
            if tile.volume_id != commit.volume_id {
                continue;
            }
            valid_tiles = valid_tiles.saturating_add(1);
            for i in 0..tile.count as usize {
                let start = i * wire;
                let end = start + wire;
                if end > tile.symbols.len() {
                    break;
                }
                match collector.add_symbol(tile.source_block, &tile.symbols[start..end]) {
                    Ok(true) => newly_completed.push(tile.source_block),
                    Ok(false) => {}
                    Err(e) => warn!("符号投递失败: {}", e),
                }
            }
        }

        for block in newly_completed {
            self.write_block(&commit, &mut collector, block)?;
        }

        self.window_valid = self.window_valid.saturating_add(valid_tiles);
        self.window_total = self.window_total.saturating_add(d.total_tiles());
        self.frames_since_report = self.frames_since_report.saturating_add(1);
        if valid_tiles > 0 {
            self.last_progress = Instant::now();
        }

        let complete = collector.is_complete();
        let blocks_completed = collector.completed_count();
        let blocks_total = collector.block_count();

        if complete {
            info!(
                "卷 {} 完成（{} 块），保存进度",
                commit.volume_id + 1,
                blocks_total
            );
            self.save_resume(true);
            self.collector = None;
            let last_volume = commit.volume_id + 1 == h.volume_count;
            let msg = self.report_message(&commit, blocks_completed, blocks_total, Vec::new());
            self.send_msg_repeated(&msg, 3);
            if last_volume {
                self.finalize_and_done()?;
                return Ok(());
            }
            // 等待下一卷 COMMIT
            self.commit = None;
            self.window_start = Instant::now();
            self.window_valid = 0;
            self.window_total = 0;
            self.frames_since_report = 0;
            return Ok(());
        }

        self.collector = Some(collector);

        let due_frames = self.frames_since_report >= self.opts.report_interval.max(1);
        let due_time = self.window_start.elapsed() > Duration::from_millis(500);
        if due_frames || due_time {
            let deficits = self
                .collector
                .as_ref()
                .map(|c| c.deficits(64))
                .unwrap_or_default();
            let msg = self.report_message(&commit, blocks_completed, blocks_total, deficits);
            self.send_msg(&msg);
            self.frames_since_report = 0;
            self.window_start = Instant::now();
            self.window_valid = 0;
            self.window_total = 0;
        }
        self.save_resume(false);
        Ok(())
    }

    fn write_block(
        &mut self,
        commit: &Commit,
        collector: &mut VolumeCollector,
        block: u16,
    ) -> OptransResult<()> {
        let Some(data) = collector.take_block(block) else {
            return Ok(());
        };
        if data.is_empty() {
            return Ok(()); // seed 的已完成块
        }
        let vol = self
            .volumes
            .get(commit.volume_id as usize)
            .copied()
            .ok_or_else(|| OptransError::InvalidArgument("卷号无规划".to_string()))?;
        let block_offset = collector.block_offset(block);
        let remain = commit.wire_len.saturating_sub(block_offset) as usize;
        let n = data.len().min(remain);
        if let Some(f) = self.file.as_mut() {
            write_range(f, vol.offset + block_offset, &data[..n])?;
        }
        if let Some(st) = self.resume.as_mut() {
            if let Some(vp) = st.volumes.get_mut(commit.volume_id as usize) {
                vp.mark_completed(block);
            }
        }
        self.blocks_since_save += 1;
        Ok(())
    }

    // ─── 反馈 ───

    fn send_msg(&self, msg: &FbMessage) {
        let Some(ch) = self.channel.as_ref() else {
            return;
        };
        if let Err(e) = feedback::send(ch as &dyn FeedbackChannel, msg) {
            warn!("写反馈失败: {}", e);
        }
    }

    fn send_msg_repeated(&self, msg: &FbMessage, times: usize) {
        for i in 0..times {
            self.send_msg(msg);
            if i + 1 < times {
                std::thread::sleep(Duration::from_millis(60));
            }
        }
    }

    fn send_ready(&self) {
        let Some(h) = self.handshake.as_ref() else {
            return;
        };
        let (flags, volume, blocks, bitmap) = self.ready_resume_info();
        let msg = FbMessage::Ready {
            session_tag: h.session_tag,
            flags,
            resume_volume: volume,
            resume_blocks: blocks,
            block_bitmap: bitmap,
            max_symbol_size: 65535,
            caps: 0,
        };
        self.send_msg(&msg);
    }

    fn ready_resume_info(&self) -> (u8, u8, u16, Vec<u8>) {
        if !self.opts.resume {
            return (0, 0, 0, Vec::new());
        }
        let Some(st) = self.resume.as_ref() else {
            return (0, 0, 0, Vec::new());
        };
        for (i, vp) in st.volumes.iter().enumerate() {
            if !vp.is_all_completed() {
                return (
                    FbMessage::READY_RESUME,
                    i as u8,
                    vp.completed_count(),
                    vp.bits.clone(),
                );
            }
        }
        (FbMessage::READY_RESUME, 0, 0, Vec::new())
    }

    fn send_ack(&self, commit_seq: u8) {
        let Some(h) = self.handshake.as_ref() else {
            return;
        };
        let msg = FbMessage::Ack {
            session_tag: h.session_tag,
            commit_seq,
        };
        self.send_msg_repeated(&msg, 3);
    }

    fn report_message(
        &self,
        commit: &Commit,
        completed: u16,
        total: u16,
        deficits: Vec<(u16, u8)>,
    ) -> FbMessage {
        let quality = if self.window_total == 0 {
            100
        } else {
            (self.window_valid.min(self.window_total) as u32 * 100 / self.window_total as u32) as u8
        };
        FbMessage::Report {
            session_tag: self.handshake.as_ref().map(|h| h.session_tag).unwrap_or(0),
            report_seq: self.report_seq,
            quality,
            tile_valid: self.window_valid,
            elapsed_ms: self
                .window_start
                .elapsed()
                .as_millis()
                .min(u16::MAX as u128) as u16,
            volume_id: commit.volume_id,
            blocks_completed: completed,
            blocks_total: total,
            deficits,
        }
    }

    fn send_done(&mut self, ok: bool, volume_id: u8) {
        let Some(h) = self.handshake.as_ref() else {
            return;
        };
        let msg = FbMessage::Done {
            session_tag: h.session_tag,
            result: ok as u8,
            volume_id,
        };
        self.send_msg_repeated(&msg, 3);
        self.report_seq = self.report_seq.wrapping_add(1);
    }

    // ─── 输出与续传 ───

    fn prepare_output(&mut self, h: &Handshake) -> OptransResult<()> {
        let volumes = plan_volumes(h.wire_size, h.volume_size as u64)?;
        if volumes.len() as u8 != h.volume_count {
            return Err(OptransError::InvalidArgument(format!(
                "握手卷数 {} 与规划 {} 不一致",
                h.volume_count,
                volumes.len()
            )));
        }
        self.volumes = volumes.clone();

        let base = match &self.opts.output {
            Some(p) => p.clone(),
            None => PathBuf::from(
                crate::common::types::sanitize_file_name(&h.file_name)
                    .unwrap_or_else(|_| "received.bin".to_string()),
            ),
        };
        let mut chosen = base.clone();
        let mut resume: Option<ResumeState> = None;
        if self.opts.resume {
            if let Some(st) = ResumeState::load(&base) {
                let part = part_path(&base);
                let part_ok = fs::metadata(&part)
                    .map(|m| m.len() == h.wire_size)
                    .unwrap_or(false);
                let structure_ok =
                    st.matches(&h.file_hash, h.symbol_size, h.volume_size, h.volume_count)
                        && st.volumes.len() == volumes.len();
                if part_ok && structure_ok {
                    let expected: Vec<u16> = volumes
                        .iter()
                        .map(|v| raptor::make_oti(v.len, h.symbol_size).source_blocks() as u16)
                        .collect();
                    let counts_ok = st
                        .volumes
                        .iter()
                        .zip(expected.iter())
                        .all(|(vp, &n)| vp.block_count == n);
                    if counts_ok {
                        info!(
                            "找到可续传进度（{} 卷，卷 {}+ 有已完成块）",
                            st.volume_count,
                            st.volumes
                                .iter()
                                .position(|v| v.completed_count() > 0)
                                .unwrap_or(0)
                        );
                        resume = Some(st);
                    }
                }
            }
        }
        if resume.is_none() {
            chosen = pick_free_output(&base);
        }

        let part = part_path(&chosen);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&part)?;
        if file.metadata()?.len() != h.wire_size {
            file.set_len(h.wire_size)?;
        }

        if resume.is_none() {
            let mut st = ResumeState::new(
                h.session_tag,
                h.file_hash,
                h.wire_hash,
                h.symbol_size,
                h.volume_size,
                h.volume_count,
            );
            st.volumes = volumes
                .iter()
                .map(|v| {
                    VolumeProgress::new(
                        raptor::make_oti(v.len, h.symbol_size).source_blocks() as u16
                    )
                })
                .collect();
            resume = Some(st);
        }

        info!("输出：{}（临时 {}）", chosen.display(), part.display());
        self.output = Some(chosen);
        self.part = Some(part);
        self.file = Some(file);
        self.resume = resume;
        self.last_save = Instant::now();
        self.blocks_since_save = 0;
        Ok(())
    }

    fn ensure_part_file(&mut self, wire_len: u64) -> OptransResult<()> {
        if self.file.is_some() {
            return Ok(());
        }
        let Some(part) = self.part.clone() else {
            return Ok(());
        };
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&part)?;
        if file.metadata()?.len() != wire_len {
            file.set_len(wire_len)?;
        }
        self.file = Some(file);
        Ok(())
    }

    fn save_resume(&mut self, force: bool) {
        if !self.opts.resume {
            return;
        }
        let Some(st) = self.resume.as_mut() else {
            return;
        };
        let Some(out) = self.output.as_ref() else {
            return;
        };
        let due = force
            || self.blocks_since_save >= 64
            || self.last_save.elapsed() > Duration::from_millis(2000);
        if !due {
            return;
        }
        st.last_module_pixels = self
            .commit
            .as_ref()
            .map(|c| c.module_pixels)
            .unwrap_or(st.last_module_pixels);
        st.last_gray_levels = self
            .commit
            .as_ref()
            .map(|c| c.gray_levels)
            .unwrap_or(st.last_gray_levels);
        if let Err(e) = st.save(out) {
            warn!("保存续传进度失败: {}", e);
        }
        self.blocks_since_save = 0;
        self.last_save = Instant::now();
    }

    fn close_output(&mut self) {
        self.file = None;
        self.output = None;
        self.part = None;
        self.resume = None;
        self.collector = None;
        self.commit = None;
        self.probe = None;
        self.volumes.clear();
    }

    fn finalize_and_done(&mut self) -> OptransResult<()> {
        let ok = self.finalize()?;
        let volume = self
            .handshake
            .as_ref()
            .map(|h| h.volume_count.saturating_sub(1))
            .unwrap_or(0);
        self.send_done(ok, volume);
        self.done = true;
        if ok {
            let path = self.output.clone().unwrap_or_default();
            info!("传输完成：{}", path.display());
            Ok(())
        } else {
            Err(OptransError::HashMismatch(
                "最终文件哈希校验失败（可保留 .part 与 resume 排查）".to_string(),
            ))
        }
    }

    fn finalize(&mut self) -> OptransResult<bool> {
        self.file.take();
        let (Some(base), Some(part), Some(h)) = (
            self.output.clone(),
            self.part.clone(),
            self.handshake.clone(),
        ) else {
            return Ok(false);
        };

        let ok = if h.zstd_used {
            let mut input = File::open(&part)?;
            let mut decoder =
                zstd::stream::read::Decoder::new(&mut input).map_err(OptransError::Io)?;
            let mut out = File::create(&base)?;
            let mut hasher = blake3::Hasher::new();
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = decoder.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])?;
            }
            out.sync_all()?;
            *hasher.finalize().as_bytes() == h.file_hash
        } else {
            fs::rename(&part, &base)?;
            hash_file(&base)? == h.file_hash
        };

        if ok {
            let _ = fs::remove_file(ResumeState::path_for(&base));
            if h.zstd_used {
                let _ = fs::remove_file(&part);
            }
        }
        Ok(ok)
    }
}

fn part_path(base: &Path) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

/// 接收端入口
pub fn run_receive29(opts: ReceiveOptions) -> OptransResult<()> {
    if opts.udp.is_some() {
        warn!("UDP 反馈尚未实现（beta.1），继续使用剪贴板");
    }
    if !opts.feedback {
        warn!("反馈已关闭：发送端将无法确认就绪，传输不会开始");
    }
    let mut rx = Receiver::new(opts.clone());
    info!("接收模式：等待画面中的 optrans 握手页…（请确保发送端握手页完整显示在屏幕上）");
    if let Some(headless_warn) = capture_hint() {
        warn!("{}", headless_warn);
    }
    loop {
        rx.tick()?;
        if rx.done {
            break;
        }
        std::thread::sleep(Duration::from_millis(opts.poll_interval_ms));
    }
    Ok(())
}

/// macOS 首次截屏需要屏幕录制权限，失败时给出提示
fn capture_hint() -> Option<String> {
    match platform::capture_full_screen() {
        Ok(_) => None,
        Err(_) => {
            Some("当前无法截屏：请在「系统设置 → 隐私与安全性 → 屏幕录制」中授权本程序".to_string())
        }
    }
}
