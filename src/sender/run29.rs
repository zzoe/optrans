//! 0.29 发送端：握手页 → 探测 → 提交 → RaptorQ 数据 → 结果
//!
//! 仅 Windows：发送端需要全屏置顶窗口。
//!
//! 与 0.28 的区别：
//! - 不盲发：先循环显示握手页，收到接收端 READY 后才进入探测；
//! - 参数由探测（有限候选）决定，失败回退引导参数 4px/8 级；
//! - 数据帧 tile 走 RS(255,217) 帧内纠错（0.28 验证过 8 级灰度可稳定纠错），
//!   再叠加 RaptorQ + 每 tile CRC；
//! - 反馈走独立剪贴板前缀 `OPTRANS-FB29:`。

use std::path::PathBuf;

#[cfg(not(target_os = "windows"))]
use crate::common::error::OptransResult;

/// 发送端选项（CLI → 运行时）
#[derive(Debug, Clone)]
pub struct SendOptions {
    pub path: PathBuf,
    pub module_pixels: Option<u32>,
    pub gray_levels: Option<u32>,
    pub frame_interval_ms: Option<u64>,
    pub symbol_size: Option<u16>,
    pub volume_size: Option<u64>,
    /// auto / off / p1
    pub probe: String,
    pub resume: bool,
    pub feedback: bool,
    pub report_interval: Option<u16>,
    pub timeout_ms: Option<u64>,
    pub udp: Option<String>,
}

impl Default for SendOptions {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            module_pixels: None,
            gray_levels: None,
            frame_interval_ms: None,
            symbol_size: None,
            volume_size: None,
            probe: "auto".to_string(),
            resume: true,
            feedback: true,
            report_interval: None,
            timeout_ms: None,
            udp: None,
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::run_send29;

#[cfg(not(target_os = "windows"))]
pub fn run_send29(_opts: SendOptions) -> OptransResult<()> {
    Err(crate::common::error::OptransError::InvalidArgument(
        "0.29 发送端仅支持 Windows（接收端支持 Windows/macOS）".to_string(),
    ))
}

#[cfg(target_os = "windows")]
mod imp {
    use std::collections::HashMap;
    use std::fs::File;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use raptorq::EncodingPacket;

    use log::{info, warn};

    use crate::common::constants::{FRAME_MARGIN_PX_DEFAULT, GRAY_LEVELS_DEFAULT};
    use crate::common::error::{OptransError, OptransResult};
    use crate::common::raptor;
    use crate::common::reed_solomon_utils::{rs_encoded_size, rs_payload_capacity};
    use crate::platform::feedback_channel::ClipboardChannel;
    use crate::platform::win32::helpers::DisplayGuard;
    use crate::platform::win32::window::SenderWindow;
    use crate::platform::{self, feedback_channel::FeedbackChannel};
    use crate::protocol::feedback::{self, FbMessage};
    use crate::protocol::frame::{ControlFrame, Phase, TILE_HEADER_LEN, Tile};
    use crate::protocol::meta::{Commit, Handshake, Probe};
    use crate::protocol::probe::{
        self, IntervalController, Params, ProbeSample, QualityWindow, candidates, repair_count,
    };
    use crate::protocol::render::{
        area_for_screen, geometry, guide_geometry, render_control, render_data,
    };
    use crate::protocol::session::{
        MAX_RETRIES, PROBE_FRAMES, STALL_TIMEOUT_MS, choose_symbol_size, is_small_file, session_tag,
    };
    use crate::protocol::volume::{check_block_limit, hash_file, prepare_wire_file, read_range};
    use crate::protocol::{
        DEFAULT_VOLUME_SIZE, GUIDE_GRAY_LEVELS, GUIDE_MODULE_PIXELS, PROBE_VOLUME_ID,
    };

    use super::SendOptions;

    /// 探测伪数据帧里每个符号的线路长度
    const PROBE_WIRE: usize = 1028;
    /// 握手页重画间隔
    const HANDSHAKE_RESEND_MS: u64 = 300;
    /// 提交帧等待 ACK 的单轮时长
    const COMMIT_WAIT_MS: u64 = 250;
    /// 反馈轮询切片
    const POLL_SLICE_MS: u64 = 40;

    fn user_abort() -> OptransError {
        OptransError::InvalidArgument("用户关闭了发送窗口".to_string())
    }

    /// 渲染并显示一帧控制帧（引导参数）
    fn show_control(
        window: &mut SenderWindow,
        cf: &ControlFrame,
        seq: u16,
        area: (u32, u32),
    ) -> OptransResult<()> {
        let pixels = render_control(cf, seq, area)?;
        let geo = guide_geometry(area)?;
        let (w, h) = geo.frame_px();
        window.update_frame(&pixels, w, h);
        Ok(())
    }

    fn show_progress(
        window: &mut SenderWindow,
        sent: u64,
        total: u64,
        missing: &[u32],
        total_blocks: u32,
    ) {
        window.update_progress(&crate::sender::progress::ProgressView {
            sent: sent.min(u32::MAX as u64) as u32,
            total: total.min(u32::MAX as u64) as u32,
            missing_blocks: missing,
            total_blocks,
        });
    }

    /// 处理窗口消息并轮询反馈；返回 false 表示窗口被关闭
    fn pump(
        window: &mut SenderWindow,
        ms: u64,
        channel: Option<&ClipboardChannel>,
        out: &mut Vec<FbMessage>,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            if !window.process_messages() {
                return false;
            }
            if let Some(ch) = channel {
                if let Some(msg) = feedback::try_recv(ch as &dyn FeedbackChannel) {
                    out.push(msg);
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            let rest = (deadline - now).as_millis().max(1) as u64;
            if !window.wait_with_message_pump(rest.min(POLL_SLICE_MS)) {
                return false;
            }
        }
    }

    /// 等接收端 READY；返回 (续传起始卷, 该卷已完成块位图)
    fn wait_ready(
        window: &mut SenderWindow,
        area: (u32, u32),
        handshake: &Handshake,
        channel: Option<&ClipboardChannel>,
        opts: &SendOptions,
    ) -> OptransResult<(u8, Vec<u8>)> {
        let body = handshake.encode()?;
        let cf = ControlFrame::new(Phase::Handshake, body);
        let mut seq = 0u16;
        let start = Instant::now();
        let timeout = opts.timeout_ms.unwrap_or(0);
        info!(
            "等待接收端就绪（握手页循环，每 {}ms 重画）…",
            HANDSHAKE_RESEND_MS
        );
        loop {
            show_control(window, &cf, seq, area)?;
            seq = seq.wrapping_add(1);
            let mut msgs = Vec::new();
            if !pump(window, HANDSHAKE_RESEND_MS, channel, &mut msgs) {
                return Err(user_abort());
            }
            for m in msgs {
                if let FbMessage::Ready {
                    session_tag,
                    flags,
                    resume_volume,
                    block_bitmap,
                    ..
                } = m
                {
                    if session_tag != handshake.session_tag {
                        continue;
                    }
                    info!("接收端已就绪");
                    if flags & FbMessage::READY_RESUME != 0 && opts.resume {
                        return Ok((resume_volume, block_bitmap));
                    }
                    return Ok((0, Vec::new()));
                }
            }
            if timeout > 0 && start.elapsed() > Duration::from_millis(timeout) {
                return Err(OptransError::TransferTimeout(format!(
                    "{}ms 内未收到接收端 READY",
                    timeout
                )));
            }
        }
    }

    /// 候选参数：按 CLI 覆盖与 probe 策略裁剪
    fn probe_candidates(opts: &SendOptions, forced: Option<Params>) -> Vec<Params> {
        if let Some(p) = forced {
            return vec![p];
        }
        if opts.probe == "off" {
            return vec![Params::new(
                GUIDE_MODULE_PIXELS as u8,
                GUIDE_GRAY_LEVELS as u8,
            )];
        }
        let mut list = candidates();
        if opts.probe == "p1" {
            list.retain(|p| p.module_pixels == GUIDE_MODULE_PIXELS as u8);
        }
        if let Some(mp) = opts.module_pixels {
            list.retain(|p| p.module_pixels == mp as u8);
        }
        if let Some(gl) = opts.gray_levels {
            list.retain(|p| p.gray_levels == gl as u8);
        }
        if list.is_empty() {
            list.push(Params::new(
                GUIDE_MODULE_PIXELS as u8,
                GUIDE_GRAY_LEVELS as u8,
            ));
        }
        list
    }

    fn params_capacity(area: (u32, u32), p: Params) -> usize {
        geometry(area, p.module_pixels as u32)
            .map(|g| g.payload_capacity(p.gray_levels as u32))
            .unwrap_or(0)
    }

    /// 探测流程：逐候选发 Probe 控制帧 + PROBE_FRAMES 个伪数据帧，收 STAT 评分
    fn run_probe(
        window: &mut SenderWindow,
        area: (u32, u32),
        channel: Option<&ClipboardChannel>,
        list: &[Params],
        session: u16,
        seq: &mut u16,
    ) -> Option<Params> {
        let mut samples: Vec<ProbeSample> = Vec::new();
        for (i, p) in list.iter().enumerate() {
            let probe_id = (i + 1) as u8;
            let body = Probe {
                probe_id,
                module_pixels: p.module_pixels,
                gray_levels: p.gray_levels,
                color: 0,
                tile_size: PROBE_WIRE as u16,
                tile_count: PROBE_FRAMES,
            };
            let cf = ControlFrame::new(Phase::Probe, body.encode());
            if show_control(window, &cf, *seq, area).is_err() {
                return None;
            }
            *seq = seq.wrapping_add(1);
            let mut msgs = Vec::new();
            if !pump(window, 200, channel, &mut msgs) {
                return None;
            }

            let start = Instant::now();
            let mut shown = 0u16;
            for j in 0..PROBE_FRAMES {
                let tile = Tile {
                    session_tag: session,
                    volume_id: PROBE_VOLUME_ID,
                    source_block: 0,
                    first_symbol: j as u32,
                    count: 1,
                    symbols: vec![0u8; PROBE_WIRE],
                };
                let payload = tile.encode();
                let pixels = match render_data(&payload, *seq, area, p) {
                    Ok(px) => px,
                    Err(e) => {
                        warn!("探测帧渲染失败 {:?}: {}", p, e);
                        break;
                    }
                };
                *seq = seq.wrapping_add(1);
                let geo = match geometry(area, p.module_pixels as u32) {
                    Ok(g) => g,
                    Err(_) => break,
                };
                let (w, h) = geo.frame_px();
                window.update_frame(&pixels, w, h);
                shown += 1;
                let mut got = Vec::new();
                if !pump(window, 200, channel, &mut got) {
                    return None;
                }
                msgs.extend(got);
            }
            if shown == 0 {
                continue;
            }

            // 等 STAT（同 probe_id / 指纹）
            let fingerprint = p.fingerprint();
            let deadline = Instant::now() + Duration::from_millis(1800);
            let mut stat = None;
            loop {
                for m in msgs.drain(..) {
                    if let FbMessage::Stat {
                        probe_id: id,
                        param_fingerprint,
                        tile_total,
                        tile_valid,
                        ..
                    } = m
                    {
                        if id == probe_id && param_fingerprint == fingerprint {
                            stat = Some((tile_total, tile_valid));
                        }
                    }
                }
                if stat.is_some() || Instant::now() >= deadline {
                    break;
                }
                let mut got = Vec::new();
                if !pump(window, 80, channel, &mut got) {
                    return None;
                }
                msgs.extend(got);
            }

            match stat {
                Some((total, valid)) => {
                    let sample = ProbeSample {
                        params: *p,
                        usable_bytes: params_capacity(area, *p),
                        elapsed_ms: start.elapsed().as_millis().min(u16::MAX as u128) as u16,
                        tile_valid: valid,
                        tile_total: total,
                    };
                    info!(
                        "探测 {:?}: 有效 {}/{}，{}ms，容量 {}B，评分 {:.1}",
                        p,
                        valid,
                        total,
                        sample.elapsed_ms,
                        sample.usable_bytes,
                        sample.score()
                    );
                    samples.push(sample);
                }
                None => warn!("探测 {:?} 未收到 STAT（超时）", p),
            }
        }
        probe::decide(&samples).map(|s| {
            info!(
                "选定参数：{}px / {} 级（评分 {:.1}）",
                s.params.module_pixels,
                s.params.gray_levels,
                s.score()
            );
            s.params
        })
    }

    fn bitmap_completed(bitmap: Option<&[u8]>, block: u32) -> bool {
        let Some(bits) = bitmap else {
            return false;
        };
        let byte = block as usize / 8;
        let bit = block as usize % 8;
        bits.get(byte).map(|b| b & (1 << bit) != 0).unwrap_or(false)
    }

    fn read_block(
        wire: &mut File,
        vol: crate::protocol::volume::VolumeInfo,
        oti: &raptorq::ObjectTransmissionInformation,
        block: u32,
    ) -> OptransResult<Vec<u8>> {
        let off = raptor::block_offset(oti, block);
        let remain = vol.len.saturating_sub(off);
        let len = (raptor::block_len(oti, block) as u64).min(remain) as usize;
        read_range(wire, vol.offset + off, len)
    }

    /// 数据阶段链路状态
    struct Link {
        area: (u32, u32),
        params: Params,
        session: u16,
        volume_id: u8,
        symbol_size: u16,
        interval: u64,
        fixed_interval: bool,
        seq: u16,
        progress_sent: u64,
        progress_total: u64,
        blocks_total: u16,
        completed: u16,
        deficits: Vec<(u16, u8)>,
        last_report_seq: Option<u16>,
        interval_ctl: IntervalController,
        loss_rate: f64,
        done: Option<bool>,
        quality_window: QualityWindow,
    }

    impl Link {
        fn new(
            area: (u32, u32),
            params: Params,
            session: u16,
            symbol_size: u16,
            progress_total: u64,
            opts: &SendOptions,
        ) -> Self {
            let interval = opts
                .frame_interval_ms
                .unwrap_or(crate::protocol::DEFAULT_FRAME_INTERVAL_MS);
            Self {
                area,
                params,
                session,
                volume_id: 0,
                symbol_size,
                interval,
                fixed_interval: opts.frame_interval_ms.is_some(),
                seq: 0,
                progress_sent: 0,
                progress_total,
                blocks_total: 0,
                completed: 0,
                deficits: Vec::new(),
                last_report_seq: None,
                interval_ctl: IntervalController::new(interval),
                loss_rate: 0.03,
                done: None,
                quality_window: QualityWindow::default(),
            }
        }

        /// 轮询窗口消息 + 反馈；false = 窗口关闭
        fn poll(
            &mut self,
            window: &mut SenderWindow,
            channel: Option<&ClipboardChannel>,
            ms: u64,
        ) -> bool {
            let mut msgs = Vec::new();
            if !pump(window, ms, channel, &mut msgs) {
                return false;
            }
            for m in msgs {
                self.absorb(m);
            }
            true
        }

        fn absorb(&mut self, m: FbMessage) {
            match m {
                FbMessage::Report {
                    session_tag,
                    report_seq,
                    quality,
                    volume_id,
                    blocks_completed,
                    blocks_total,
                    deficits,
                    ..
                } if session_tag == self.session && volume_id == self.volume_id => {
                    if self.last_report_seq == Some(report_seq) {
                        return;
                    }
                    self.last_report_seq = Some(report_seq);
                    if blocks_total > 0 {
                        self.blocks_total = blocks_total;
                    }
                    self.completed = blocks_completed;
                    self.deficits = deficits;
                    if self.quality_window.observe(quality as u16, 100) {
                        warn!("连续低质量窗口；若持续将中断本卷并重新握手");
                    }
                    if !self.fixed_interval {
                        let loss = 1.0 - quality as f64 / 100.0;
                        self.loss_rate = (self.loss_rate * 0.7 + loss * 0.3).clamp(0.0, 0.5);
                        self.interval = self.interval_ctl.observe(quality, loss);
                    }
                }
                FbMessage::Done {
                    session_tag,
                    result,
                    ..
                } if session_tag == self.session => {
                    self.done = Some(result != 0);
                }
                _ => {}
            }
        }

        fn show_payload(
            &mut self,
            window: &mut SenderWindow,
            channel: Option<&ClipboardChannel>,
            payload: &[u8],
        ) -> OptransResult<bool> {
            let seq = self.seq;
            self.seq = self.seq.wrapping_add(1);
            let pixels = match render_data(payload, seq, self.area, &self.params) {
                Ok(p) => p,
                Err(e) => {
                    warn!("数据帧渲染失败: {}", e);
                    return Ok(false);
                }
            };
            let geo = geometry(self.area, self.params.module_pixels as u32)?;
            let (w, h) = geo.frame_px();
            window.update_frame(&pixels, w, h);
            let missing: Vec<u32> = self.deficits.iter().map(|d| d.0 as u32).collect();
            show_progress(
                window,
                self.progress_sent,
                self.progress_total,
                &missing,
                self.blocks_total as u32,
            );
            if !self.poll(window, channel, self.interval) {
                return Err(user_abort());
            }
            Ok(true)
        }

        /// 把一串符号（同一源块）按帧容量装帧发送
        fn send_symbols(
            &mut self,
            window: &mut SenderWindow,
            channel: Option<&ClipboardChannel>,
            block: u16,
            wires: &[Vec<u8>],
        ) -> OptransResult<bool> {
            if wires.is_empty() {
                return Ok(true);
            }
            let cap = params_capacity(self.area, self.params);
            let raw_cap = rs_payload_capacity(cap);
            let wire = self.symbol_size as usize + 4;
            let per = ((raw_cap.saturating_sub(TILE_HEADER_LEN)) / wire).clamp(1, 255);
            let mut i = 0usize;
            while i < wires.len() {
                let n = (wires.len() - i).min(per);
                let mut symbols = Vec::with_capacity(n * wire);
                for w in &wires[i..i + n] {
                    symbols.extend_from_slice(w);
                }
                let tile = Tile {
                    session_tag: self.session,
                    volume_id: self.volume_id,
                    source_block: block,
                    first_symbol: i as u32,
                    count: n as u8,
                    symbols,
                };
                let payload = tile.encode();
                self.progress_sent = self.progress_sent.saturating_add(n as u64);
                if !self.show_payload(window, channel, &payload)? {
                    return Ok(false);
                }
                i += n;
            }
            Ok(true)
        }

        fn send_volume(
            &mut self,
            window: &mut SenderWindow,
            channel: Option<&ClipboardChannel>,
            wire: &mut File,
            vol: crate::protocol::volume::VolumeInfo,
            resume_bits: Option<&[u8]>,
        ) -> OptransResult<()> {
            let oti = raptor::make_oti(vol.len, self.symbol_size);
            self.volume_id = vol.id;
            self.blocks_total = u16::from(oti.source_blocks());
            self.completed = 0;
            self.deficits.clear();
            self.last_report_seq = None;

            let block_count = u32::from(oti.source_blocks());
            let mut repairs_sent: HashMap<u32, u32> = HashMap::new();
            let mut sent_blocks = 0u32;
            for b in 0..block_count {
                if bitmap_completed(resume_bits, b) {
                    continue;
                }
                // 接收端可能在上一个块发完后就已收齐整卷（修复符号无需再发）
                if self.blocks_total > 0 && self.completed >= self.blocks_total {
                    break;
                }
                let k = raptor::block_symbols(&oti, b);
                let repair = repair_count(k, self.loss_rate.max(0.03), 256);
                let data = read_block(wire, vol, &oti, b)?;
                let (sys, rep) = raptor::encode_block(&oti, b, &data, repair);
                let mut wires: Vec<Vec<u8>> = Vec::with_capacity(sys.len() + rep.len());
                for p in sys.into_iter().chain(rep.into_iter()) {
                    wires.push(p.serialize());
                }
                repairs_sent.insert(b, repair);
                sent_blocks += 1;
                if !self.send_symbols(window, channel, b as u16, &wires)? {
                    return Err(user_abort());
                }
                if sent_blocks % 8 == 0 {
                    info!(
                        "卷 {}：已发送 {}/{} 个源块，{} 已确认完成",
                        vol.id, sent_blocks, block_count, self.completed
                    );
                }
            }

            if sent_blocks == 0 {
                // 续传卷的所有块都已完成（可能崩溃在“写块”与“卷完成”之间）。
                // 发一个占位符号触发接收端重新检查完整性并回报。
                let wire = vec![0u8; self.symbol_size as usize + 4];
                if !self.send_symbols(window, channel, 0, &[wire])? {
                    return Err(user_abort());
                }
            }

            // 等接收端确认整卷完成；按 REPORT 缺口补发新的修复符号
            let mut last_completed = self.completed;
            let mut last_progress = Instant::now();
            let mut last_resend = Instant::now();
            loop {
                if let Some(ok) = self.done {
                    if !ok {
                        return Err(OptransError::HashMismatch(
                            "接收端校验失败（DONE result=0）".to_string(),
                        ));
                    }
                    return Ok(());
                }
                if self.completed >= self.blocks_total {
                    return Ok(());
                }
                if self.completed > last_completed {
                    last_completed = self.completed;
                    last_progress = Instant::now();
                }
                if last_progress.elapsed() > Duration::from_millis(STALL_TIMEOUT_MS) {
                    return Err(OptransError::TransferTimeout(format!(
                        "卷 {} 在 {}ms 内没有进展（完成 {}/{}）",
                        vol.id, STALL_TIMEOUT_MS, self.completed, self.blocks_total
                    )));
                }
                if !self.deficits.is_empty() && last_resend.elapsed() > Duration::from_millis(1200)
                {
                    let items = std::mem::take(&mut self.deficits);
                    for (blk, need) in items.into_iter().take(48) {
                        let offset = *repairs_sent.get(&(blk as u32)).unwrap_or(&0);
                        let count = (need as u32).max(3) + 4;
                        let data = read_block(wire, vol, &oti, blk as u32)?;
                        let rep =
                            raptor::encode_repair_packets(&oti, blk as u32, &data, offset, count);
                        repairs_sent.insert(blk as u32, offset + count);
                        let wires: Vec<Vec<u8>> = rep
                            .into_iter()
                            .map(|p: EncodingPacket| p.serialize())
                            .collect();
                        if !self.send_symbols(window, channel, blk, &wires)? {
                            return Err(user_abort());
                        }
                    }
                    last_resend = Instant::now();
                }
                if !self.poll(window, channel, 120) {
                    return Err(user_abort());
                }
            }
        }
    }

    /// 提交帧 + 等 ACK（最多 MAX_RETRIES 轮）
    fn commit_and_wait_ack(
        window: &mut SenderWindow,
        area: (u32, u32),
        channel: Option<&ClipboardChannel>,
        commit: &Commit,
        session: u16,
        seq: &mut u16,
    ) -> OptransResult<bool> {
        let cf = ControlFrame::new(Phase::Commit, commit.encode());
        for _ in 0..MAX_RETRIES {
            show_control(window, &cf, *seq, area)?;
            *seq = seq.wrapping_add(1);
            let mut msgs = Vec::new();
            if !pump(window, COMMIT_WAIT_MS, channel, &mut msgs) {
                return Ok(false);
            }
            for m in msgs {
                if let FbMessage::Ack {
                    session_tag,
                    commit_seq,
                } = m
                {
                    if session_tag == session && commit_seq == commit.commit_seq {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// 等最终 DONE（失败/超时只告警）
    fn wait_done(
        window: &mut SenderWindow,
        channel: Option<&ClipboardChannel>,
        session: u16,
        timeout_ms: u64,
    ) -> Option<bool> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let mut msgs = Vec::new();
            if !pump(window, 120, channel, &mut msgs) {
                return None;
            }
            for m in msgs {
                if let FbMessage::Done {
                    session_tag,
                    result,
                    ..
                } = m
                {
                    if session_tag == session {
                        return Some(result != 0);
                    }
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
        }
    }

    fn guess_total_packets(
        volumes: &[crate::protocol::volume::VolumeInfo],
        symbol_size: u16,
    ) -> u64 {
        let mut total = 0u64;
        for v in volumes {
            let oti = raptor::make_oti(v.len, symbol_size);
            for b in 0..u32::from(oti.source_blocks()) {
                total += u64::from(raptor::block_symbols(&oti, b)) + 3;
            }
        }
        total
    }

    pub fn run_send29(opts: SendOptions) -> OptransResult<()> {
        if opts.udp.is_some() {
            warn!("UDP 反馈尚未实现（beta.1），继续使用剪贴板");
        }
        if !opts.feedback {
            warn!("反馈已关闭：发送端会一直停留在握手页（接收端无法确认）");
        }
        let path = opts.path.clone();
        if !path.is_file() {
            return Err(OptransError::InvalidArgument(format!(
                "文件不存在或不是普通文件: {}",
                path.display()
            )));
        }
        let _display_guard = DisplayGuard::new();

        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file.bin")
            .to_string();
        let file_size = std::fs::metadata(&path)?.len();
        info!("文件: {}（{} 字节）", file_name, file_size);
        let file_hash = hash_file(Path::new(&path))?;
        let wire_file = prepare_wire_file(&path)?;
        let wire_hash = hash_file(&wire_file.path)?;
        let mut wire_handle = File::open(&wire_file.path)?;
        info!(
            "传输载荷: {} 字节（zstd={}）",
            wire_file.size, wire_file.zstd_used
        );

        let session = session_tag(&wire_hash);
        let volume_size = opts
            .volume_size
            .unwrap_or(DEFAULT_VOLUME_SIZE)
            .clamp(64 * 1024, u32::MAX as u64);
        let volumes = crate::protocol::volume::plan_volumes(wire_file.size, volume_size)?;
        let volume_count = volumes.len() as u8;

        let (sw, sh) = platform::screen_size();
        let area = area_for_screen((sw, sh));
        let guide = guide_geometry(area)?;

        let forced_params = opts
            .module_pixels
            .zip(opts.gray_levels)
            .map(|(m, g)| Params::new(m as u8, g as u8));
        let mut list = probe_candidates(&opts, forced_params);
        // 0.29.1 起数据帧 tile 恢复 RS(255,217) 纠错（0.28 验证过 8 级灰度
        // 经远程桌面视频流可稳定纠错）。符号大小按帧容量扣除 RS 纠错开销后
        // 计算：4px/8 级帧容量约 36530B，RS 有效载荷约 31031B，故默认选
        // 30720 字节符号（而非 32768，RS 编码后会超出帧容量）。
        let base_cap = match forced_params {
            Some(p) => params_capacity(area, p),
            None => guide.payload_capacity(GRAY_LEVELS_DEFAULT),
        };
        let raw_cap = rs_payload_capacity(base_cap);
        let symbol_size = opts
            .symbol_size
            .unwrap_or_else(|| choose_symbol_size(raw_cap));
        let wire_need = symbol_size as usize + 4 + TILE_HEADER_LEN;
        if symbol_size == 0 || rs_encoded_size(wire_need) > base_cap {
            return Err(OptransError::InvalidArgument(format!(
                "符号大小 {} 经 RS 编码后（{} 字节）无法放进帧容量 {}，请降低 --symbol-size 或提高灰度级",
                symbol_size,
                rs_encoded_size(wire_need),
                base_cap
            )));
        }
        list.retain(|p| rs_encoded_size(wire_need) <= params_capacity(area, *p));
        if list.is_empty() {
            return Err(OptransError::InvalidArgument(format!(
                "没有候选参数能容纳 {} 字节的符号，请降低 --symbol-size",
                symbol_size
            )));
        }
        for v in &volumes {
            check_block_limit(v, symbol_size)?;
        }

        let handshake = Handshake {
            session_tag: session,
            file_name: file_name.clone(),
            file_size,
            file_hash,
            wire_hash,
            wire_size: wire_file.size,
            symbol_size,
            volume_size: volume_size as u32,
            volume_count,
            zstd_used: wire_file.zstd_used,
            flags: if opts.resume {
                Handshake::FLAG_RESUME
            } else {
                0
            },
        };
        let handshake_body = handshake.encode()?;
        if handshake_body.len() + 6 > crate::protocol::MAX_CONTROL_BYTES {
            return Err(OptransError::InvalidArgument(
                "握手报文过长（文件名需 ≤240 字节）".to_string(),
            ));
        }
        info!(
            "会话 {:04X}，{} 卷（每卷 {} 字节），符号 {} 字节，引导 {}px/{} 级",
            session, volume_count, volume_size, symbol_size, GUIDE_MODULE_PIXELS, GUIDE_GRAY_LEVELS
        );

        let mut window = SenderWindow::create_sized(
            GUIDE_MODULE_PIXELS,
            guide.modules_w,
            guide.modules_h,
            FRAME_MARGIN_PX_DEFAULT,
        )?;
        let channel = if opts.feedback {
            Some(platform::feedback_channel())
        } else {
            None
        };
        show_progress(&mut window, 0, 1, &[], 1);
        let channel_ref = channel.as_ref();

        let mut seq = 0u16;
        let (resume_volume, resume_bitmap) =
            wait_ready(&mut window, area, &handshake, channel_ref, &opts)?;
        if resume_volume > 0 || !resume_bitmap.is_empty() {
            info!(
                "续传：从卷 {} 开始（该卷已完成 {} 个源块）",
                resume_volume as u32 + 1,
                resume_bitmap.iter().map(|b| b.count_ones()).sum::<u32>()
            );
        }

        // 参数选择：小文件 / 强制参数 / probe=off 跳过探测
        let skip_probe = forced_params.is_some()
            || opts.probe == "off"
            || list.len() == 1
            || is_small_file(wire_file.size, guide.payload_capacity(GRAY_LEVELS_DEFAULT));
        let params = if skip_probe {
            forced_params
                .unwrap_or_else(|| Params::new(GUIDE_MODULE_PIXELS as u8, GUIDE_GRAY_LEVELS as u8))
        } else {
            run_probe(&mut window, area, channel_ref, &list, session, &mut seq).unwrap_or_else(
                || {
                    warn!("探测没有可用结果，回退引导参数 4px/8 级");
                    Params::new(GUIDE_MODULE_PIXELS as u8, GUIDE_GRAY_LEVELS as u8)
                },
            )
        };
        let cap = params_capacity(area, params);
        let wire_need = symbol_size as usize + 4 + TILE_HEADER_LEN;
        if rs_encoded_size(wire_need) > cap {
            return Err(OptransError::InvalidArgument(format!(
                "选定参数 {:?} 的帧容量 {} 放不下 RS 编码后的符号 {}（{} 字节），请降低 --symbol-size",
                params,
                cap,
                symbol_size,
                rs_encoded_size(wire_need)
            )));
        }
        info!(
            "数据参数：{}px / {} 级，帧容量约 {}B",
            params.module_pixels, params.gray_levels, cap
        );

        let total_packets = guess_total_packets(&volumes, symbol_size);
        let mut link = Link::new(area, params, session, symbol_size, total_packets, &opts);

        let mut commit_seq = 0u8;
        let mut user_done = false;
        for (idx, vol) in volumes.iter().enumerate() {
            if idx < resume_volume as usize {
                continue;
            }
            commit_seq = commit_seq.wrapping_add(1);
            let commit = Commit {
                module_pixels: params.module_pixels,
                gray_levels: params.gray_levels,
                color: 0,
                symbol_size,
                volume_id: vol.id,
                volume_size: volume_size as u32,
                wire_len: vol.len,
                commit_seq,
            };
            info!(
                "提交卷 {}/{}：{} 字节（commit_seq={}）",
                idx + 1,
                volume_count,
                vol.len,
                commit_seq
            );
            if !commit_and_wait_ack(&mut window, area, channel_ref, &commit, session, &mut seq)? {
                return Err(OptransError::TransferTimeout(format!(
                    "卷 {} 提交后未收到接收端 ACK",
                    vol.id
                )));
            }
            let bits = if idx == resume_volume as usize && !resume_bitmap.is_empty() {
                Some(resume_bitmap.as_slice())
            } else {
                None
            };
            match link.send_volume(&mut window, channel_ref, &mut wire_handle, *vol, bits) {
                Ok(()) => {
                    info!("卷 {}/{} 已完成", idx + 1, volume_count);
                }
                Err(e) => {
                    return Err(e);
                }
            }

            if idx + 1 == volume_count as usize {
                match wait_done(&mut window, channel_ref, session, 10_000) {
                    Some(true) => info!("接收端校验通过"),
                    Some(false) => {
                        return Err(OptransError::HashMismatch(
                            "接收端最终文件校验失败".to_string(),
                        ));
                    }
                    None => warn!("未收到最终 DONE（数据已发完，接收端可能仍在写盘）"),
                }
                user_done = true;
            }
        }

        if !user_done {
            info!("所有卷已发送");
        }
        wire_file.cleanup();
        Ok(())
    }
}
