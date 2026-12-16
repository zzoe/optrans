//! 断点续传进度文件
//!
//! 路径固定为 `<输出>.optrans-resume`，内容：
//! `"OTR2" + 会话/哈希/符号/卷表 + 每卷源块完成位图 + 上次参数 + CRC16`。
//!
//! 写入采用 `tmp + rename` 原子替换；每 2 秒或每完成 64 个源块保存一次。
//! 续传条件：`file_hash + symbol_size + volume_size + volume_count` 全部一致。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::common::crc::crc16_xmodem;
use crate::common::error::{OptransError, OptransResult};
use crate::protocol::codec::{Reader, Writer};

/// 进度文件魔术字
pub const MAGIC: &[u8; 4] = b"OTR2";

/// 每卷源块完成位图
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeProgress {
    pub block_count: u16,
    /// 每位对应一个源块；1 = 已完成
    pub bits: Vec<u8>,
}

impl VolumeProgress {
    pub fn new(block_count: u16) -> Self {
        Self {
            block_count,
            bits: vec![0u8; (block_count as usize).div_ceil(8)],
        }
    }

    pub fn is_completed(&self, block: u16) -> bool {
        if block >= self.block_count {
            return false;
        }
        let b = block as usize;
        self.bits[b / 8] & (1 << (b % 8)) != 0
    }

    pub fn mark_completed(&mut self, block: u16) {
        if block < self.block_count {
            let b = block as usize;
            self.bits[b / 8] |= 1 << (b % 8);
        }
    }

    pub fn completed_count(&self) -> u16 {
        self.bits
            .iter()
            .map(|b| b.count_ones() as u16)
            .sum::<u16>()
            .min(self.block_count)
    }

    pub fn is_all_completed(&self) -> bool {
        self.completed_count() == self.block_count
    }
}

/// 续传状态
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    pub session_tag: u16,
    pub file_hash: [u8; 32],
    pub wire_hash: [u8; 32],
    pub symbol_size: u16,
    pub volume_size: u32,
    pub volume_count: u8,
    pub volumes: Vec<VolumeProgress>,
    pub last_module_pixels: u8,
    pub last_gray_levels: u8,
}

impl ResumeState {
    pub fn new(
        session_tag: u16,
        file_hash: [u8; 32],
        wire_hash: [u8; 32],
        symbol_size: u16,
        volume_size: u32,
        volume_count: u8,
    ) -> Self {
        Self {
            session_tag,
            file_hash,
            wire_hash,
            symbol_size,
            volume_size,
            volume_count,
            volumes: vec![VolumeProgress::new(0); volume_count as usize],
            last_module_pixels: 0,
            last_gray_levels: 0,
        }
    }

    /// 是否与当前传输匹配
    pub fn matches(
        &self,
        file_hash: &[u8; 32],
        symbol_size: u16,
        volume_size: u32,
        volume_count: u8,
    ) -> bool {
        self.file_hash == *file_hash
            && self.symbol_size == symbol_size
            && self.volume_size == volume_size
            && self.volume_count == volume_count
            && self.volumes.len() == volume_count as usize
    }

    /// 编码为字节流
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(128);
        w.bytes(MAGIC)
            .u16(self.session_tag)
            .bytes(&self.file_hash)
            .bytes(&self.wire_hash)
            .u16(self.symbol_size)
            .u32(self.volume_size)
            .u8(self.volume_count)
            .u8(self.last_module_pixels)
            .u8(self.last_gray_levels);
        for v in &self.volumes {
            w.u16(v.block_count);
            w.u16(v.bits.len() as u16);
            w.bytes(&v.bits);
        }
        let body = w.finish();
        let crc = crc16_xmodem(&body);
        let mut out = body;
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// 从字节流解析
    pub fn decode(bytes: &[u8]) -> OptransResult<Self> {
        if bytes.len() < 6 {
            return Err(OptransError::FrameDecode("续传文件过短".to_string()));
        }
        let crc_recv = u16::from_le_bytes([bytes[bytes.len() - 2], bytes[bytes.len() - 1]]);
        if crc16_xmodem(&bytes[..bytes.len() - 2]) != crc_recv {
            return Err(OptransError::FrameDecode("续传文件 CRC 失败".to_string()));
        }
        let mut r = Reader::new(&bytes[..bytes.len() - 2]);
        if r.bytes(4)? != MAGIC {
            return Err(OptransError::FrameDecode(
                "续传文件魔术字不匹配".to_string(),
            ));
        }
        let session_tag = r.u16()?;
        let file_hash = r.array::<32>()?;
        let wire_hash = r.array::<32>()?;
        let symbol_size = r.u16()?;
        let volume_size = r.u32()?;
        let volume_count = r.u8()?;
        let last_module_pixels = r.u8()?;
        let last_gray_levels = r.u8()?;
        let mut volumes = Vec::with_capacity(volume_count as usize);
        for _ in 0..volume_count {
            let block_count = r.u16()?;
            let bit_len = r.u16()? as usize;
            if bit_len != (block_count as usize).div_ceil(8) {
                return Err(OptransError::FrameDecode("续传位图长度不匹配".to_string()));
            }
            let bits = r.bytes(bit_len)?.to_vec();
            volumes.push(VolumeProgress { block_count, bits });
        }
        if !r.is_empty() {
            return Err(OptransError::FrameDecode(
                "续传文件尾部多余数据".to_string(),
            ));
        }
        Ok(Self {
            session_tag,
            file_hash,
            wire_hash,
            symbol_size,
            volume_size,
            volume_count,
            volumes,
            last_module_pixels,
            last_gray_levels,
        })
    }

    pub fn path_for(output: &Path) -> PathBuf {
        let mut name = output.as_os_str().to_os_string();
        name.push(".optrans-resume");
        PathBuf::from(name)
    }

    /// 原子保存
    pub fn save(&self, output: &Path) -> OptransResult<()> {
        let path = Self::path_for(output);
        let tmp = path.with_extension("tmp");
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&self.encode())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// 读取已有进度（不存在或损坏返回 `None`）
    pub fn load(output: &Path) -> Option<Self> {
        let path = Self::path_for(output);
        let bytes = fs::read(path).ok()?;
        Self::decode(&bytes).ok()
    }
}

/// 输出冲突时依次尝试 `.1`、`.2`…
pub fn pick_free_output(base: &Path) -> PathBuf {
    if !base.exists() {
        return base.to_path_buf();
    }
    for i in 1..=999u32 {
        let mut name = base.as_os_str().to_os_string();
        name.push(format!(".{}", i));
        let cand = PathBuf::from(name);
        if !cand.exists() {
            return cand;
        }
    }
    base.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_operations() {
        let mut p = VolumeProgress::new(20);
        assert_eq!(p.completed_count(), 0);
        p.mark_completed(3);
        p.mark_completed(19);
        assert!(p.is_completed(3));
        assert!(!p.is_completed(4));
        assert_eq!(p.completed_count(), 2);
        assert!(!p.is_all_completed());
    }

    #[test]
    fn resume_roundtrip_and_save() {
        let mut st = ResumeState::new(0x1234, [1u8; 32], [2u8; 32], 16384, 1 << 30, 2);
        st.volumes[0] = VolumeProgress::new(5);
        st.volumes[0].mark_completed(1);
        st.volumes[0].mark_completed(4);
        st.volumes[1] = VolumeProgress::new(3);
        st.last_module_pixels = 3;
        st.last_gray_levels = 16;

        let bytes = st.encode();
        assert_eq!(ResumeState::decode(&bytes).unwrap(), st);

        let output =
            std::env::temp_dir().join(format!("optrans-resume-{}.bin", std::process::id()));
        st.save(&output).unwrap();
        assert_eq!(ResumeState::load(&output).unwrap(), st);
        let _ = std::fs::remove_file(ResumeState::path_for(&output));
        let _ = std::fs::remove_file(&output);
    }

    #[test]
    fn resume_match_requires_all_fields() {
        let st = ResumeState::new(1, [1u8; 32], [2u8; 32], 16384, 1 << 30, 1);
        assert!(st.matches(&[1u8; 32], 16384, 1 << 30, 1));
        assert!(!st.matches(&[9u8; 32], 16384, 1 << 30, 1));
        assert!(!st.matches(&[1u8; 32], 8192, 1 << 30, 1));
    }

    #[test]
    fn pick_free_output_appends_suffix() {
        let base = std::env::temp_dir().join(format!("optrans-out-{}.bin", std::process::id()));
        fs::write(&base, b"x").unwrap();
        let chosen = pick_free_output(&base);
        assert_ne!(chosen, base);
        assert!(chosen.to_string_lossy().ends_with(".1"));
        let _ = fs::remove_file(&base);
    }
}
