//! 单卷 RaptorQ 收集器
//!
//! 接收端按 `Commit` 建立本卷 OTI，然后把 tile 里的符号逐个投递。
//! 每块独立解码，完成后立刻可以落盘（不必等整卷）。

use std::collections::HashSet;

use raptorq::{EncodingPacket, ObjectTransmissionInformation};

use crate::common::error::{OptransError, OptransResult};
use crate::common::raptor::{self, BlockDecoder};

/// 单卷收集器
pub struct VolumeCollector {
    oti: ObjectTransmissionInformation,
    volume_id: u8,
    symbol_size: u16,
    decoders: Vec<Option<BlockDecoder>>,
    seen: Vec<HashSet<u32>>,
    blocks: Vec<Option<Vec<u8>>>,
    completed: u16,
}

impl VolumeCollector {
    /// `wire_len` 是本卷在压缩后 wire 文件中的字节数
    pub fn new(wire_len: u64, symbol_size: u16, volume_id: u8) -> Self {
        let oti = raptor::make_oti(wire_len, symbol_size);
        let block_count = oti.source_blocks() as usize;
        Self {
            decoders: (0..block_count)
                .map(|i| Some(BlockDecoder::new(&oti, i as u32)))
                .collect(),
            seen: vec![HashSet::new(); block_count],
            blocks: vec![None; block_count],
            completed: 0,
            oti,
            volume_id,
            symbol_size,
        }
    }

    pub fn volume_id(&self) -> u8 {
        self.volume_id
    }

    pub fn oti(&self) -> &ObjectTransmissionInformation {
        &self.oti
    }

    pub fn symbol_size(&self) -> u16 {
        self.symbol_size
    }

    pub fn block_count(&self) -> u16 {
        self.oti.source_blocks() as u16
    }

    pub fn completed_count(&self) -> u16 {
        self.completed
    }

    pub fn is_complete(&self) -> bool {
        self.completed == self.block_count()
    }

    /// 某块的原始字节数（可能含补零）
    pub fn block_len(&self, block: u16) -> usize {
        raptor::block_len(&self.oti, block as u32)
    }

    pub fn block_offset(&self, block: u16) -> u64 {
        raptor::block_offset(&self.oti, block as u32)
    }

    /// 是否已收到该块
    pub fn is_block_complete(&self, block: u16) -> bool {
        self.blocks
            .get(block as usize)
            .map(|b| b.is_some())
            .unwrap_or(false)
    }

    /// 投递一个符号。
    ///
    /// 返回 `Ok(true)` 表示本次投递使该源块刚刚完成。
    pub fn add_symbol(&mut self, source_block: u16, wire: &[u8]) -> OptransResult<bool> {
        let block = source_block as usize;
        if block >= self.decoders.len() {
            return Err(OptransError::FrameDecode(format!(
                "源块号越界: {} / {}",
                source_block,
                self.decoders.len()
            )));
        }
        if self.blocks[block].is_some() {
            return Ok(false);
        }
        if wire.len() != self.symbol_size as usize + 4 {
            return Err(OptransError::FrameDecode(format!(
                "符号长度不匹配: {}（期望 {}）",
                wire.len(),
                self.symbol_size as usize + 4
            )));
        }
        let packet = EncodingPacket::deserialize(wire);
        let id = packet.payload_id();
        if id.source_block_number() as u16 != source_block {
            return Err(OptransError::FrameDecode(format!(
                "符号块号不匹配: 头 {} / 期望 {}",
                id.source_block_number(),
                source_block
            )));
        }
        if !self.seen[block].insert(id.encoding_symbol_id()) {
            return Ok(false);
        }
        let dec = self.decoders[block]
            .as_mut()
            .ok_or_else(|| OptransError::FrameDecode("解码器缺失".to_string()))?;
        if let Some(data) = dec.push(packet) {
            self.blocks[block] = Some(data);
            self.completed += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 续传：把已完成的源块直接标记为完成（数据已在磁盘上）
    pub fn seed_complete(&mut self, block: u16) {
        let b = block as usize;
        if b < self.blocks.len() && self.blocks[b].is_none() {
            self.blocks[b] = Some(Vec::new());
            self.completed += 1;
        }
    }

    /// 取出已完成的块数据（长度 = 块补齐长度）
    pub fn take_block(&mut self, block: u16) -> Option<Vec<u8>> {
        self.blocks.get_mut(block as usize)?.take()
    }

    /// 已收到但尚未完成的块所需符号数估计（用于 REPORT 缺口）
    pub fn deficits(&self, max: usize) -> Vec<(u16, u8)> {
        let mut out = Vec::new();
        for b in 0..self.block_count() {
            if self.blocks[b as usize].is_some() {
                continue;
            }
            let k = raptor::block_symbols(&self.oti, b as u32) as usize;
            let missing = k.saturating_sub(self.seen[b as usize].len());
            // 已收满但尚未解出时，补 2 个修复符号打破僵局
            let deficit = if missing == 0 { 2 } else { missing + 2 };
            out.push((b, deficit.min(u8::MAX as usize) as u8));
            if out.len() >= max {
                break;
            }
        }
        out
    }

    /// 该块还需多少符号才能到 K（估算，用于展示）
    pub fn missing_symbols(&self, block: u16) -> usize {
        let b = block as usize;
        if b >= self.seen.len() {
            return 0;
        }
        let k = raptor::block_symbols(&self.oti, block as u32) as usize;
        k.saturating_sub(self.seen[b].len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::raptor::encode_block;

    fn data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[test]
    fn collects_single_block_with_losses() {
        let oti = raptor::make_oti(64 * 1024, 1024);
        assert_eq!(oti.source_blocks(), 1);
        let block = data(64 * 1024);
        let (sys, rep) = encode_block(&oti, 0, &block, 12);

        let mut c = VolumeCollector::new(64 * 1024, 1024, 0);
        // 丢掉前 12 个系统符号，用 12 个修复符号补齐
        for p in sys.into_iter().skip(12) {
            c.add_symbol(0, &p.serialize()).unwrap();
        }
        assert!(!c.is_complete());
        for p in rep {
            c.add_symbol(0, &p.serialize()).unwrap();
        }
        assert!(c.is_complete());
        assert_eq!(c.completed_count(), 1);
        assert_eq!(c.take_block(0).unwrap(), block);
    }

    #[test]
    fn duplicate_symbols_do_not_complete_block() {
        let block = data(8 * 1024);
        let oti = raptor::make_oti(8 * 1024, 1024);
        let (sys, _) = encode_block(&oti, 0, &block, 0);
        let mut c = VolumeCollector::new(8 * 1024, 1024, 0);
        let first = sys[0].serialize();
        for _ in 0..8 {
            c.add_symbol(0, &first).unwrap();
        }
        assert!(!c.is_complete());
        // 剩余系统符号补齐
        for p in sys.into_iter().skip(1) {
            c.add_symbol(0, &p.serialize()).unwrap();
        }
        assert!(c.is_complete());
    }

    #[test]
    fn deficits_reports_incomplete_blocks() {
        let oti = raptor::make_oti(32 * 1024, 1024);
        let (sys, _) = encode_block(&oti, 0, &data(32 * 1024), 0);
        let mut c = VolumeCollector::new(32 * 1024, 1024, 3);
        for p in sys.into_iter().take(4) {
            c.add_symbol(0, &p.serialize()).unwrap();
        }
        let d = c.deficits(8);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].0, 0);
        assert!(d[0].1 >= 2);
    }

    #[test]
    fn rejects_wrong_symbol_length() {
        let mut c = VolumeCollector::new(4096, 1024, 0);
        assert!(c.add_symbol(0, &[0u8; 10]).is_err());
    }
}
