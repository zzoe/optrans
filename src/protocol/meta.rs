//! 控制帧载荷：握手 / 公告 / 提交 / 探测

use crate::common::error::{OptransError, OptransResult};
use crate::protocol::codec::{Reader, Writer};

/// 握手载荷：完整 meta + OTI 参数
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    pub session_tag: u16,
    pub file_name: String,
    pub file_size: u64,
    pub file_hash: [u8; 32],
    pub wire_hash: [u8; 32],
    pub wire_size: u64,
    pub symbol_size: u16,
    pub volume_size: u32,
    pub volume_count: u8,
    pub zstd_used: bool,
    /// bit0: 发送端支持续传
    pub flags: u8,
}

impl Handshake {
    pub const FLAG_RESUME: u8 = 1;

    pub fn encode(&self) -> OptransResult<Vec<u8>> {
        let name = self.file_name.as_bytes();
        if name.len() > 240 {
            return Err(OptransError::InvalidArgument(format!(
                "文件名过长: {} 字节（上限 240）",
                name.len()
            )));
        }
        let mut w = Writer::with_capacity(140 + name.len());
        w.u16(self.session_tag)
            .u8(name.len() as u8)
            .bytes(name)
            .u64(self.file_size)
            .bytes(&self.file_hash)
            .bytes(&self.wire_hash)
            .u64(self.wire_size)
            .u16(self.symbol_size)
            .u32(self.volume_size)
            .u8(self.volume_count)
            .u8(self.zstd_used as u8)
            .u8(self.flags);
        Ok(w.finish())
    }

    pub fn decode(body: &[u8]) -> OptransResult<Self> {
        let mut r = Reader::new(body);
        let session_tag = r.u16()?;
        let name_len = r.u8()? as usize;
        let name = r.bytes(name_len)?;
        let file_name = String::from_utf8(name.to_vec())
            .map_err(|_| OptransError::FrameDecode("文件名不是合法 UTF-8".to_string()))?;
        let file_size = r.u64()?;
        let file_hash = r.array::<32>()?;
        let wire_hash = r.array::<32>()?;
        let wire_size = r.u64()?;
        let symbol_size = r.u16()?;
        let volume_size = r.u32()?;
        let volume_count = r.u8()?;
        let zstd_used = r.u8()? != 0;
        let flags = r.u8()?;
        if symbol_size == 0 || wire_size == 0 || volume_size == 0 || volume_count == 0 {
            return Err(OptransError::FrameDecode("握手参数非法".to_string()));
        }
        Ok(Self {
            session_tag,
            file_name,
            file_size,
            file_hash,
            wire_hash,
            wire_size,
            symbol_size,
            volume_size,
            volume_count,
            zstd_used,
            flags,
        })
    }
}

/// 公告载荷：下一组数据参数
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Announce {
    pub module_pixels: u8,
    pub gray_levels: u8,
    pub color: u8,
    pub effective_seq: u32,
}

impl Announce {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(7);
        w.u8(self.module_pixels)
            .u8(self.gray_levels)
            .u8(self.color)
            .u32(self.effective_seq);
        w.finish()
    }

    pub fn decode(body: &[u8]) -> OptransResult<Self> {
        let mut r = Reader::new(body);
        Ok(Self {
            module_pixels: r.u8()?,
            gray_levels: r.u8()?,
            color: r.u8()?,
            effective_seq: r.u32()?,
        })
    }
}

/// 提交载荷：最终参数 + 本卷 OTI 输入
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Commit {
    pub module_pixels: u8,
    pub gray_levels: u8,
    pub color: u8,
    pub symbol_size: u16,
    pub volume_id: u8,
    pub volume_size: u32,
    pub wire_len: u64,
    pub commit_seq: u8,
}

impl Commit {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(19);
        w.u8(self.module_pixels)
            .u8(self.gray_levels)
            .u8(self.color)
            .u16(self.symbol_size)
            .u8(self.volume_id)
            .u32(self.volume_size)
            .u64(self.wire_len)
            .u8(self.commit_seq);
        w.finish()
    }

    pub fn decode(body: &[u8]) -> OptransResult<Self> {
        let mut r = Reader::new(body);
        let c = Self {
            module_pixels: r.u8()?,
            gray_levels: r.u8()?,
            color: r.u8()?,
            symbol_size: r.u16()?,
            volume_id: r.u8()?,
            volume_size: r.u32()?,
            wire_len: r.u64()?,
            commit_seq: r.u8()?,
        };
        if c.symbol_size == 0 || c.wire_len == 0 || !(2..=64).contains(&c.gray_levels) {
            return Err(OptransError::FrameDecode("提交参数非法".to_string()));
        }
        Ok(c)
    }
}

/// 探测载荷：候选参数 + probe_id
///
/// 探测数据帧紧随本控制帧之后，使用 `PROBE_VOLUME_ID` 伪卷号，
/// 接收端按 `tile_count` 收满后回 STAT。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub probe_id: u8,
    pub module_pixels: u8,
    pub gray_levels: u8,
    pub color: u8,
    /// 探测帧中 RaptorQ 符号的线路长度（含 4B payload id）
    pub tile_size: u16,
    /// 后续探测数据帧数量
    pub tile_count: u16,
}

impl Probe {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(8);
        w.u8(self.probe_id)
            .u8(self.module_pixels)
            .u8(self.gray_levels)
            .u8(self.color)
            .u16(self.tile_size)
            .u16(self.tile_count);
        w.finish()
    }

    pub fn decode(body: &[u8]) -> OptransResult<Self> {
        let mut r = Reader::new(body);
        let p = Self {
            probe_id: r.u8()?,
            module_pixels: r.u8()?,
            gray_levels: r.u8()?,
            color: r.u8()?,
            tile_size: r.u16()?,
            tile_count: r.u16()?,
        };
        if p.module_pixels == 0 || p.tile_size == 0 || p.tile_count == 0 {
            return Err(OptransError::FrameDecode("探测参数非法".to_string()));
        }
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_roundtrip() {
        let h = Handshake {
            session_tag: 0xBEEF,
            file_name: "测试.bin".to_string(),
            file_size: 123456789,
            file_hash: [7u8; 32],
            wire_hash: [9u8; 32],
            wire_size: 42_000_000,
            symbol_size: 16384,
            volume_size: 1 << 30,
            volume_count: 3,
            zstd_used: true,
            flags: Handshake::FLAG_RESUME,
        };
        let body = h.encode().unwrap();
        assert!(body.len() <= 250);
        assert_eq!(Handshake::decode(&body).unwrap(), h);
    }

    #[test]
    fn announce_commit_probe_roundtrip() {
        let a = Announce {
            module_pixels: 3,
            gray_levels: 16,
            color: 0,
            effective_seq: 99,
        };
        assert_eq!(Announce::decode(&a.encode()).unwrap(), a);

        let c = Commit {
            module_pixels: 2,
            gray_levels: 8,
            color: 0,
            symbol_size: 32768,
            volume_id: 1,
            volume_size: 1 << 30,
            wire_len: 700_000_000,
            commit_seq: 4,
        };
        assert_eq!(Commit::decode(&c.encode()).unwrap(), c);

        let p = Probe {
            probe_id: 3,
            module_pixels: 4,
            gray_levels: 16,
            color: 0,
            tile_size: 8196,
            tile_count: 3,
        };
        assert_eq!(Probe::decode(&p.encode()).unwrap(), p);
    }

    #[test]
    fn rejects_invalid_commit() {
        let body = Commit {
            module_pixels: 4,
            gray_levels: 8,
            color: 0,
            symbol_size: 0,
            volume_id: 0,
            volume_size: 1,
            wire_len: 1,
            commit_seq: 0,
        }
        .encode();
        assert!(Commit::decode(&body).is_err());
    }
}
