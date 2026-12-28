//! 控制帧与 tile 线格式
//!
//! 控制帧（握手 / 公告 / 探测 / 提交 / 轮次结束）走物理 `FrameType::Meta`，
//! 载荷不做 RS；数据帧走 `FrameType::Data`，载荷由若干 tile 拼接：
//!
//! ```text
//! tile = session_tag(2) + volume_id(1) + source_block(2) + first_symbol(3)
//!        + count(1) + crc16(2) + count × symbol_wire
//! ```
//!
//! `symbol_wire` 是 RaptorQ [`EncodingPacket::serialize`] 后的长度，
//! 即 OTI 的 `symbol_size + 4`（4 字节 FEC Payload ID）。

use crate::common::crc::crc16_xmodem;
use crate::common::error::{OptransError, OptransResult};
use crate::common::types::{FormatInfo, FrameType};
use crate::encoder::frame::Frame;
use crate::protocol::codec::{Reader, Writer};
use crate::protocol::{MAGIC, MAX_CONTROL_BYTES, VERSION};

/// 控制帧阶段
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    /// 握手：完整 meta + OTI（引导参数）
    Handshake = 1,
    /// 公告：下一组数据参数 + 生效帧号
    Announce = 2,
    /// 提交：最终参数 + OTI（引导参数）
    Commit = 3,
    /// 探测：候选参数 + probe_id（引导参数）
    Probe = 4,
    /// 轮次结束标记
    PassEnd = 5,
}

impl Phase {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Phase::Handshake),
            2 => Some(Phase::Announce),
            3 => Some(Phase::Commit),
            4 => Some(Phase::Probe),
            5 => Some(Phase::PassEnd),
            _ => None,
        }
    }
}

/// 控制帧：`magic(2) + version(1) + phase(1) + body + crc16(2)`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlFrame {
    pub phase: Phase,
    pub body: Vec<u8>,
}

impl ControlFrame {
    pub fn new(phase: Phase, body: Vec<u8>) -> Self {
        Self { phase, body }
    }

    /// 编码为物理帧载荷
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(self.body.len() + 6);
        w.u16(MAGIC)
            .u8(VERSION)
            .u8(self.phase as u8)
            .bytes(&self.body);
        let mut out = w.finish();
        let crc = crc16_xmodem(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// 从物理帧载荷解析
    pub fn parse(bytes: &[u8]) -> OptransResult<Self> {
        if bytes.len() < 6 || bytes.len() > MAX_CONTROL_BYTES {
            return Err(OptransError::FrameDecode(format!(
                "控制帧长度非法: {}",
                bytes.len()
            )));
        }
        let mut r = Reader::new(bytes);
        let magic = r.u16()?;
        let version = r.u8()?;
        let phase_raw = r.u8()?;
        if magic != MAGIC {
            return Err(OptransError::FrameDecode(format!(
                "控制帧魔术字不匹配: 0x{:04X}",
                magic
            )));
        }
        if version != VERSION {
            return Err(OptransError::FrameDecode(format!(
                "控制帧版本不支持: {}",
                version
            )));
        }
        let phase = Phase::from_u8(phase_raw)
            .ok_or_else(|| OptransError::FrameDecode(format!("未知控制帧阶段: {}", phase_raw)))?;

        // CRC 覆盖 magic..body（头 4 字节 + 载荷）
        let body_len = bytes.len() - 4 - 2;
        let crc_recv = u16::from_le_bytes([bytes[bytes.len() - 2], bytes[bytes.len() - 1]]);
        let crc_calc = crc16_xmodem(&bytes[..4 + body_len]);
        if crc_recv != crc_calc {
            return Err(OptransError::FrameDecode(format!(
                "控制帧 CRC 失败: 收到 0x{:04X}, 计算 0x{:04X}",
                crc_recv, crc_calc
            )));
        }
        let body = bytes[4..4 + body_len].to_vec();
        Ok(Self { phase, body })
    }
}

/// RaptorQ 符号在线路上的长度
pub fn symbol_wire_len(symbol_size: u16) -> usize {
    symbol_size as usize + 4
}

/// 每 tile 头部字节数（含 CRC）
pub const TILE_HEADER_LEN: usize = 11;

/// 单个数据 tile
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    pub session_tag: u16,
    pub volume_id: u8,
    pub source_block: u16,
    pub first_symbol: u32,
    pub count: u8,
    /// `count × symbol_wire` 字节
    pub symbols: Vec<u8>,
}

impl Tile {
    /// 编码为线格式
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(9 + self.symbols.len());
        self.encode_header(&mut w);
        w.bytes(&self.symbols);
        let body = w.finish();
        let crc = crc16_xmodem(&body);
        let mut out = Vec::with_capacity(body.len() + 2);
        out.extend_from_slice(&body[..9]);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&body[9..]);
        out
    }

    fn encode_header(&self, w: &mut Writer) {
        w.u16(self.session_tag)
            .u8(self.volume_id)
            .u16(self.source_block)
            .u24(self.first_symbol)
            .u8(self.count);
    }

    /// 从载荷开头解析一个 tile；`count` 为 0 或越界视为损坏。
    /// 返回 `(tile, 消耗字节数, crc_ok)`。
    pub fn parse_one(payload: &[u8], symbol_wire: usize) -> OptransResult<(Tile, usize, bool)> {
        if payload.len() < TILE_HEADER_LEN || symbol_wire == 0 {
            return Err(OptransError::FrameDecode("tile 载荷不足".to_string()));
        }
        let mut r = Reader::new(payload);
        let session_tag = r.u16()?;
        let volume_id = r.u8()?;
        let source_block = r.u16()?;
        let first_symbol = r.u24()?;
        let count = r.u8()?;
        let crc_recv = r.u16()?;
        let need = count as usize * symbol_wire;
        if need > r.remaining() {
            return Err(OptransError::FrameDecode(format!(
                "tile 符号不足: 声明 {} 字节，剩余 {}",
                need,
                r.remaining()
            )));
        }
        let symbols = r.bytes(need)?.to_vec();
        let crc_calc = {
            let mut w = Writer::with_capacity(9 + symbols.len());
            w.u16(session_tag)
                .u8(volume_id)
                .u16(source_block)
                .u24(first_symbol)
                .u8(count)
                .bytes(&symbols);
            crc16_xmodem(w.finish().as_slice())
        };
        let tile = Tile {
            session_tag,
            volume_id,
            source_block,
            first_symbol,
            count,
            symbols,
        };
        Ok((tile, TILE_HEADER_LEN + need, crc_calc == crc_recv))
    }

    /// 解析整帧载荷中的所有 tile；返回 `(有效 tile, 坏 CRC tile 数)`。
    ///
    /// 坏 tile 依然按 `count` 前移，避免一坏全弃。
    pub fn parse_all(payload: &[u8], symbol_wire: usize) -> (Vec<Tile>, usize) {
        let mut tiles = Vec::new();
        let mut bad = 0usize;
        let mut pos = 0usize;
        while pos + TILE_HEADER_LEN <= payload.len() {
            match Tile::parse_one(&payload[pos..], symbol_wire) {
                Ok((tile, used, crc_ok)) => {
                    if crc_ok && tile.count > 0 {
                        tiles.push(tile);
                    } else {
                        bad += 1;
                    }
                    if used == 0 {
                        break;
                    }
                    pos += used;
                }
                Err(_) => {
                    bad += 1;
                    break;
                }
            }
        }
        (tiles, bad)
    }
}

/// 构建控制帧的物理容器（`FrameType::Meta`，免 RS）
pub fn build_control(control: &ControlFrame, seq: u16) -> OptransResult<Frame> {
    let payload = control.encode();
    if payload.len() > MAX_CONTROL_BYTES {
        return Err(OptransError::InvalidArgument(format!(
            "控制帧过长: {} 字节（上限 {}）",
            payload.len(),
            MAX_CONTROL_BYTES
        )));
    }
    let info = FormatInfo {
        frame_type: FrameType::Meta,
        frame_sequence: seq,
        block_index: 0,
        total_blocks: 0,
        payload_bytes: payload.len() as u32,
        encoding_mode_bit: 1,
    };
    Ok(Frame {
        format_info: info,
        encoded_payload: payload,
    })
}

/// 构建数据帧的物理容器（`FrameType::Data`，载荷经 RS(255,217) 纠错）
///
/// `payload` 是原始 tile 字节；`format_info.payload_bytes` 记录原始长度，
/// `encoded_payload` 为 RS 编码后的字节（接收端按 `rs_encoded_size(payload_bytes)`
/// 提取并纠错还原）。远程桌面视频流下 8 级灰度会有约 1% 模块误判，靠 RS
/// 每 255 字节块纠 19 字节错误保证数据帧可用。
pub fn build_data(payload: Vec<u8>, seq: u16) -> OptransResult<Frame> {
    if payload.is_empty() {
        return Err(OptransError::InvalidArgument(
            "数据帧载荷不得为空".to_string(),
        ));
    }
    if payload.len() >= (1 << 21) {
        return Err(OptransError::InvalidArgument(format!(
            "数据帧载荷超出格式信息上限: {}",
            payload.len()
        )));
    }
    let info = FormatInfo {
        frame_type: FrameType::Data,
        frame_sequence: seq,
        block_index: 0,
        total_blocks: 0,
        payload_bytes: payload.len() as u32,
        encoding_mode_bit: 1,
    };
    let encoder = crate::encoder::reed_solomon::RsEncoder::new();
    let encoded_payload = encoder.encode(&payload)?;
    Ok(Frame {
        format_info: info,
        encoded_payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_roundtrip_and_crc() {
        let cf = ControlFrame::new(Phase::Probe, vec![9, 8, 7, 6]);
        let bytes = cf.encode();
        assert_eq!(ControlFrame::parse(&bytes).unwrap(), cf);

        let mut bad = bytes.clone();
        bad[5] ^= 0xFF;
        assert!(ControlFrame::parse(&bad).is_err());
    }

    #[test]
    fn control_rejects_short_and_bad_version() {
        assert!(ControlFrame::parse(&[0]).is_err());
        let mut bytes = ControlFrame::new(Phase::Handshake, vec![]).encode();
        bytes[2] = 9;
        assert!(ControlFrame::parse(&bytes).is_err());
    }

    #[test]
    fn tile_roundtrip_and_bad_crc() {
        let tile = Tile {
            session_tag: 0x1234,
            volume_id: 2,
            source_block: 7,
            first_symbol: 70_000,
            count: 1,
            symbols: (0..32u8).collect(),
        };
        let bytes = tile.encode();
        assert_eq!(bytes.len(), TILE_HEADER_LEN + 32);
        let (parsed, used, ok) = Tile::parse_one(&bytes, 32).unwrap();
        assert!(ok);
        assert_eq!(used, bytes.len());
        assert_eq!(parsed, tile);

        let mut bad = bytes.clone();
        bad[12] ^= 0xFF;
        let (_, _, ok) = Tile::parse_one(&bad, 32).unwrap();
        assert!(!ok);
    }

    #[test]
    fn parse_all_skips_bad_tile() {
        let mk = |blk: u16| Tile {
            session_tag: 1,
            volume_id: 0,
            source_block: blk,
            first_symbol: 0,
            count: 1,
            symbols: vec![blk as u8; 8],
        };
        let mut payload = mk(1).encode();
        let mut bad = mk(2).encode();
        bad[5] ^= 0xFF;
        payload.extend_from_slice(&bad);
        payload.extend_from_slice(&mk(3).encode());
        let (tiles, bad_count) = Tile::parse_all(&payload, 8);
        assert_eq!(bad_count, 1);
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[0].source_block, 1);
        assert_eq!(tiles[1].source_block, 3);
    }

    #[test]
    fn build_data_sets_format_info() {
        let f = build_data(vec![1, 2, 3], 42).unwrap();
        assert_eq!(f.format_info.frame_type, FrameType::Data);
        assert_eq!(f.format_info.frame_sequence, 42);
        assert_eq!(f.format_info.payload_bytes, 3);
        assert_eq!(
            f.encoded_payload.len(),
            crate::common::reed_solomon_utils::rs_encoded_size(3)
        );
        let decoded = crate::decoder::reed_solomon::RsDecoder::new()
            .decode_with_len(&f.encoded_payload, 3)
            .unwrap();
        assert_eq!(decoded, vec![1, 2, 3]);
    }
}
