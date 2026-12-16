//! RaptorQ 无速率码封装（RFC 6330）
//!
//! 按**源块**粒度封装 raptorq crate，避免把整个文件驻留内存：
//! - 发送端每块只持有 `K × symbol_size` 字节，编码完即释放；
//! - 接收端每块独立解码，rank 满足即产出该块明文。
//!
//! 符号大小受 RFC 约束（≤ 65535），且必须与 OTI 中的 `symbol_size` 一致。

use raptorq::{
    EncodingPacket, ObjectTransmissionInformation, SourceBlockDecoder, SourceBlockEncoder,
    partition,
};

/// RFC 6330 允许的最大符号长度。
pub const MAX_SYMBOL_SIZE: u16 = 65535;

/// 构造 OTI。`symbol_size` 必须 ≤ [`MAX_SYMBOL_SIZE`]。
///
/// 使用 crate 默认参数（解码内存约 10MB/块），源块数由 OTI 自动决定；
/// 超大文件应由上层分卷，保证 `source_blocks() ≤ 255`。
pub fn make_oti(transfer_len: u64, symbol_size: u16) -> ObjectTransmissionInformation {
    assert!(symbol_size > 0 && symbol_size <= MAX_SYMBOL_SIZE);
    ObjectTransmissionInformation::with_defaults(transfer_len, symbol_size)
}

/// 第 `block_id` 块的符号数。
pub fn block_symbols(oti: &ObjectTransmissionInformation, block_id: u32) -> u32 {
    let kt = oti.transfer_length().div_ceil(oti.symbol_size() as u64) as u32;
    let (kl, ks, zl, _zs) = partition(kt, oti.source_blocks());
    if block_id < zl { kl } else { ks }
}

/// 第 `block_id` 块的原始字节数（未补零前的理论上限，等于符号数 × 符号大小）。
pub fn block_len(oti: &ObjectTransmissionInformation, block_id: u32) -> usize {
    block_symbols(oti, block_id) as usize * oti.symbol_size() as usize
}

/// 文件在 `block_id` 块中的起始偏移。
pub fn block_offset(oti: &ObjectTransmissionInformation, block_id: u32) -> u64 {
    let kt = oti.transfer_length().div_ceil(oti.symbol_size() as u64) as u32;
    let (kl, ks, zl, _zs) = partition(kt, oti.source_blocks());
    if block_id < zl {
        block_id as u64 * kl as u64 * oti.symbol_size() as u64
    } else {
        zl as u64 * kl as u64 * oti.symbol_size() as u64
            + (block_id - zl) as u64 * ks as u64 * oti.symbol_size() as u64
    }
}

/// 编码一个源块，返回（系统符号，修复符号）。
///
/// `data` 必须是该块补齐到 `block_len` 的完整字节；不足会补零。
pub fn encode_block(
    oti: &ObjectTransmissionInformation,
    block_id: u32,
    data: &[u8],
    repair_count: u32,
) -> (Vec<EncodingPacket>, Vec<EncodingPacket>) {
    let len = block_len(oti, block_id);
    let mut buf;
    let block: &[u8] = if data.len() < len {
        buf = vec![0u8; len];
        buf[..data.len()].copy_from_slice(data);
        &buf
    } else {
        &data[..len]
    };
    let encoder = SourceBlockEncoder::new(block_id as u8, oti, block);
    (
        encoder.source_packets(),
        encoder.repair_packets(0, repair_count),
    )
}

/// 只生成修复符号：`symbol_offset` 是相对修复符号序列的起点。
///
/// 重发缺口时必须推进 offset，否则会重复发送同一批 ESI，接收端会按重复丢弃。
pub fn encode_repair_packets(
    oti: &ObjectTransmissionInformation,
    block_id: u32,
    data: &[u8],
    symbol_offset: u32,
    count: u32,
) -> Vec<EncodingPacket> {
    let len = block_len(oti, block_id);
    let mut buf;
    let block: &[u8] = if data.len() < len {
        buf = vec![0u8; len];
        buf[..data.len()].copy_from_slice(data);
        &buf
    } else {
        &data[..len]
    };
    let encoder = SourceBlockEncoder::new(block_id as u8, oti, block);
    encoder.repair_packets(symbol_offset, count)
}

/// 单源块解码器。
pub struct BlockDecoder {
    inner: SourceBlockDecoder,
}

impl BlockDecoder {
    pub fn new(oti: &ObjectTransmissionInformation, block_id: u32) -> Self {
        let len = block_len(oti, block_id) as u64;
        Self {
            inner: SourceBlockDecoder::new(block_id as u8, oti, len),
        }
    }

    /// 投递一个符号；凑够秩时返回该块明文（长度 = `block_len`）。
    pub fn push(&mut self, packet: EncodingPacket) -> Option<Vec<u8>> {
        self.inner.decode(std::iter::once(packet))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_single_block() {
        let oti = make_oti(256 * 1024, 1024);
        assert_eq!(oti.source_blocks(), 1);
        let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let (sys, _rep) = encode_block(&oti, 0, &data, 0);
        let mut dec = BlockDecoder::new(&oti, 0);
        let mut out = None;
        for p in sys {
            if let Some(v) = dec.push(p) {
                out = Some(v);
            }
        }
        assert_eq!(out.unwrap(), data);
    }

    #[test]
    fn repair_offsets_are_distinct() {
        let oti = make_oti(64 * 1024, 1024);
        let data: Vec<u8> = (0..64 * 1024).map(|i| (i % 233) as u8).collect();
        let first = encode_repair_packets(&oti, 0, &data, 0, 8);
        let second = encode_repair_packets(&oti, 0, &data, 8, 8);
        let a: Vec<u32> = first
            .iter()
            .map(|p| p.payload_id().encoding_symbol_id())
            .collect();
        let b: Vec<u32> = second
            .iter()
            .map(|p| p.payload_id().encoding_symbol_id())
            .collect();
        assert_eq!(a.len(), 8);
        assert_eq!(b.len(), 8);
        assert!(a.iter().all(|x| !b.contains(x)), "补发的 ESI 不能重复");
    }

    #[test]
    fn repair_recovers_losses() {
        let oti = make_oti(128 * 1024, 1024);
        let data: Vec<u8> = (0..128 * 1024).map(|i| (i % 239) as u8).collect();
        let (sys, rep) = encode_block(&oti, 0, &data, 16);
        // 丢掉 16 个系统符号，用 16 个修复符号补
        let mut dec = BlockDecoder::new(&oti, 0);
        let mut out = None;
        for (i, p) in sys.into_iter().enumerate() {
            if i < 16 {
                continue;
            }
            if let Some(v) = dec.push(p) {
                out = Some(v);
            }
        }
        for p in rep {
            if out.is_none()
                && let Some(v) = dec.push(p)
            {
                out = Some(v);
            }
        }
        assert_eq!(out.unwrap(), data);
    }
}
