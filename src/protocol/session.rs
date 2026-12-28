//! 会话状态、超时与发送计划

use crate::common::error::{OptransError, OptransResult};
use crate::protocol::volume::{VolumeInfo, plan_volumes};

/// 发送端状态（见设计文档第 2 节）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// H0：循环握手页，等待 READY
    Handshake,
    /// H1：参数探测
    Probing,
    /// H2：提交并等待 ACK
    Committing,
    /// H3：数据
    Data,
    /// H4：结果
    Result,
}

/// 每轮超时（毫秒）
pub const ROUND_TIMEOUT_MS: u64 = 2000;
/// 心跳丢失阈值（毫秒）
pub const HEARTBEAT_TIMEOUT_MS: u64 = 3000;
/// 无进展判定（毫秒）
pub const STALL_TIMEOUT_MS: u64 = 15_000;
/// 每轮重发次数
pub const MAX_RETRIES: u8 = 3;
/// 小文件阈值（帧数）
pub const SMALL_FILE_FRAMES: u64 = 20;
/// 探测每组帧数
pub const PROBE_FRAMES: u16 = 3;

/// 由 wire 哈希生成会话标签（取前两字节，避免 0）
pub fn session_tag(wire_hash: &[u8; 32]) -> u16 {
    let tag = u16::from_le_bytes([wire_hash[0], wire_hash[1]]);
    if tag == 0 { 0x4F32 } else { tag }
}

/// 发送计划：符号大小 + 分卷
#[derive(Debug, Clone)]
pub struct SendPlan {
    pub symbol_size: u16,
    pub volumes: Vec<VolumeInfo>,
}

/// 候选符号大小（RFC 上限 65535）
pub const SYMBOL_SIZE_CANDIDATES: [u16; 5] = [8192, 16384, 30720, 32768, 65535];

/// 选择能放进一帧的最大候选符号（至少保留 1 个 tile 的空间）
pub fn choose_symbol_size(frame_capacity: usize) -> u16 {
    let usable = frame_capacity.saturating_sub(12);
    let mut chosen = SYMBOL_SIZE_CANDIDATES[0];
    for s in SYMBOL_SIZE_CANDIDATES {
        if s as usize + 4 <= usable {
            chosen = s;
        }
    }
    chosen
}

/// 构建发送计划
pub fn make_plan(
    wire_size: u64,
    volume_size: u64,
    frame_capacity: usize,
    forced_symbol_size: Option<u16>,
) -> OptransResult<SendPlan> {
    let symbol_size = forced_symbol_size.unwrap_or_else(|| choose_symbol_size(frame_capacity));
    if symbol_size == 0 {
        return Err(OptransError::InvalidArgument(
            "符号大小不能为 0".to_string(),
        ));
    }
    let volumes = plan_volumes(wire_size, volume_size)?;
    for v in &volumes {
        crate::protocol::volume::check_block_limit(v, symbol_size)?;
    }
    Ok(SendPlan {
        symbol_size,
        volumes,
    })
}

/// 小文件：按默认参数估算帧数
pub fn is_small_file(wire_size: u64, frame_capacity: usize) -> bool {
    frame_capacity > 0 && (wire_size / frame_capacity as u64) < SMALL_FILE_FRAMES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_tag_nonzero() {
        assert_eq!(session_tag(&[0u8; 32]), 0x4F32);
        let mut h = [0u8; 32];
        h[0] = 0x34;
        h[1] = 0x12;
        assert_eq!(session_tag(&h), 0x1234);
    }

    #[test]
    fn symbol_size_fits_capacity() {
        assert_eq!(choose_symbol_size(1000), 8192); // 容量不足时仍取最小值
        assert_eq!(choose_symbol_size(20_000), 16384);
        assert_eq!(choose_symbol_size(50_000), 32768);
        assert_eq!(choose_symbol_size(100_000), 65535);
    }

    #[test]
    fn plan_has_symbol_and_volumes() {
        let plan = make_plan(3 << 20, 1 << 20, 50_000, None).unwrap();
        assert_eq!(plan.symbol_size, 32768);
        assert_eq!(plan.volumes.len(), 3);
    }
}
