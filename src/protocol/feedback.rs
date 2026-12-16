//! 0.29 反馈报文（剪贴板单槽）
//!
//! 线格式：`magic(2) + version(1) + type(1) + seq(1) + flags(1) + body + crc16(2)`，
//! 总长 ≤ 512 字节。文本承载为 `OPTRANS-FB29:<base64>`。

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::common::crc::crc16_xmodem;
use crate::common::error::{OptransError, OptransResult};
use crate::platform::feedback_channel::FeedbackChannel;
use crate::protocol::codec::{Reader, Writer};
use crate::protocol::{MAGIC, VERSION};

/// 0.29 反馈剪贴板前缀（与 0.28 区分）
pub const PREFIX: &str = "OPTRANS-FB29:";

/// 报文最大长度
pub const MAX_MESSAGE_BYTES: usize = 512;

/// 报文类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FbType {
    Ready = 0x11,
    Stat = 0x12,
    Report = 0x13,
    Ack = 0x14,
    Done = 0x15,
}

impl FbType {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x11 => Some(FbType::Ready),
            0x12 => Some(FbType::Stat),
            0x13 => Some(FbType::Report),
            0x14 => Some(FbType::Ack),
            0x15 => Some(FbType::Done),
            _ => None,
        }
    }
}

/// 反馈报文
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FbMessage {
    /// READY：接收端就绪 + 续传信息 + 能力
    Ready {
        session_tag: u16,
        flags: u8,
        resume_volume: u8,
        resume_blocks: u16,
        block_bitmap: Vec<u8>,
        max_symbol_size: u16,
        caps: u8,
    },
    /// STAT：单组探测结果
    Stat {
        probe_id: u8,
        param_fingerprint: u16,
        tile_total: u16,
        tile_valid: u16,
        crc_fail: u16,
        elapsed_ms: u16,
        gray_hist: [u8; 8],
    },
    /// REPORT：数据阶段进度与缺口
    Report {
        session_tag: u16,
        report_seq: u16,
        quality: u8,
        tile_valid: u16,
        elapsed_ms: u16,
        volume_id: u8,
        blocks_completed: u16,
        blocks_total: u16,
        deficits: Vec<(u16, u8)>,
    },
    /// ACK：确认提交
    Ack { session_tag: u16, commit_seq: u8 },
    /// DONE：传输结果
    Done {
        session_tag: u16,
        result: u8,
        volume_id: u8,
    },
}

impl FbMessage {
    pub const READY_RESUME: u8 = 1;

    fn type_id(&self) -> FbType {
        match self {
            FbMessage::Ready { .. } => FbType::Ready,
            FbMessage::Stat { .. } => FbType::Stat,
            FbMessage::Report { .. } => FbType::Report,
            FbMessage::Ack { .. } => FbType::Ack,
            FbMessage::Done { .. } => FbType::Done,
        }
    }

    /// 编码为二进制报文
    pub fn encode(&self) -> OptransResult<Vec<u8>> {
        let mut w = Writer::with_capacity(64);
        w.u16(MAGIC)
            .u8(VERSION)
            .u8(self.type_id() as u8)
            .u8(0)
            .u8(0);
        match self {
            FbMessage::Ready {
                session_tag,
                flags,
                resume_volume,
                resume_blocks,
                block_bitmap,
                max_symbol_size,
                caps,
            } => {
                if block_bitmap.len() > MAX_MESSAGE_BYTES - 20 {
                    return Err(OptransError::InvalidArgument(
                        "READY 续传位图过长".to_string(),
                    ));
                }
                w.u16(*session_tag)
                    .u8(*flags)
                    .u8(*resume_volume)
                    .u16(*resume_blocks)
                    .u16(block_bitmap.len() as u16)
                    .bytes(block_bitmap)
                    .u16(*max_symbol_size)
                    .u8(*caps);
            }
            FbMessage::Stat {
                probe_id,
                param_fingerprint,
                tile_total,
                tile_valid,
                crc_fail,
                elapsed_ms,
                gray_hist,
            } => {
                w.u8(*probe_id)
                    .u16(*param_fingerprint)
                    .u16(*tile_total)
                    .u16(*tile_valid)
                    .u16(*crc_fail)
                    .u16(*elapsed_ms)
                    .bytes(gray_hist);
            }
            FbMessage::Report {
                session_tag,
                report_seq,
                quality,
                tile_valid,
                elapsed_ms,
                volume_id,
                blocks_completed,
                blocks_total,
                deficits,
            } => {
                if deficits.len() > 64 {
                    return Err(OptransError::InvalidArgument(
                        "REPORT 缺口条目超过 64".to_string(),
                    ));
                }
                w.u16(*session_tag)
                    .u16(*report_seq)
                    .u8(*quality)
                    .u16(*tile_valid)
                    .u16(*elapsed_ms)
                    .u8(*volume_id)
                    .u16(*blocks_completed)
                    .u16(*blocks_total)
                    .u8(deficits.len() as u8);
                for (block, deficit) in deficits {
                    w.u16(*block).u8(*deficit);
                }
            }
            FbMessage::Ack {
                session_tag,
                commit_seq,
            } => {
                w.u16(*session_tag).u8(*commit_seq);
            }
            FbMessage::Done {
                session_tag,
                result,
                volume_id,
            } => {
                w.u16(*session_tag).u8(*result).u8(*volume_id);
            }
        }
        let body = w.finish();
        if body.len() + 2 > MAX_MESSAGE_BYTES {
            return Err(OptransError::InvalidArgument(format!(
                "反馈报文过长: {} 字节",
                body.len() + 2
            )));
        }
        let crc = crc16_xmodem(&body);
        let mut out = body;
        out.extend_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    /// 解码二进制报文
    pub fn decode(bytes: &[u8]) -> OptransResult<Self> {
        if bytes.len() < 8 || bytes.len() > MAX_MESSAGE_BYTES {
            return Err(OptransError::FrameDecode(format!(
                "反馈报文长度非法: {}",
                bytes.len()
            )));
        }
        let crc_recv = u16::from_le_bytes([bytes[bytes.len() - 2], bytes[bytes.len() - 1]]);
        let crc_calc = crc16_xmodem(&bytes[..bytes.len() - 2]);
        if crc_recv != crc_calc {
            return Err(OptransError::FrameDecode("反馈报文 CRC 失败".to_string()));
        }
        let mut r = Reader::new(&bytes[..bytes.len() - 2]);
        let magic = r.u16()?;
        let version = r.u8()?;
        let ty = r.u8()?;
        let _seq = r.u8()?;
        let _flags = r.u8()?;
        if magic != MAGIC || version != VERSION {
            return Err(OptransError::FrameDecode(format!(
                "反馈报文头不匹配: magic=0x{:04X} ver={}",
                magic, version
            )));
        }
        let ty = FbType::from_u8(ty)
            .ok_or_else(|| OptransError::FrameDecode(format!("未知反馈类型: {}", ty)))?;
        let msg = match ty {
            FbType::Ready => {
                let session_tag = r.u16()?;
                let flags = r.u8()?;
                let resume_volume = r.u8()?;
                let resume_blocks = r.u16()?;
                let bitmap_len = r.u16()? as usize;
                let block_bitmap = r.bytes(bitmap_len)?.to_vec();
                let max_symbol_size = r.u16()?;
                let caps = r.u8()?;
                FbMessage::Ready {
                    session_tag,
                    flags,
                    resume_volume,
                    resume_blocks,
                    block_bitmap,
                    max_symbol_size,
                    caps,
                }
            }
            FbType::Stat => {
                let probe_id = r.u8()?;
                let param_fingerprint = r.u16()?;
                let tile_total = r.u16()?;
                let tile_valid = r.u16()?;
                let crc_fail = r.u16()?;
                let elapsed_ms = r.u16()?;
                let gray_hist = r.array::<8>()?;
                FbMessage::Stat {
                    probe_id,
                    param_fingerprint,
                    tile_total,
                    tile_valid,
                    crc_fail,
                    elapsed_ms,
                    gray_hist,
                }
            }
            FbType::Report => {
                let session_tag = r.u16()?;
                let report_seq = r.u16()?;
                let quality = r.u8()?;
                let tile_valid = r.u16()?;
                let elapsed_ms = r.u16()?;
                let volume_id = r.u8()?;
                let blocks_completed = r.u16()?;
                let blocks_total = r.u16()?;
                let n = r.u8()? as usize;
                let mut deficits = Vec::with_capacity(n.min(64));
                for _ in 0..n {
                    deficits.push((r.u16()?, r.u8()?));
                }
                FbMessage::Report {
                    session_tag,
                    report_seq,
                    quality,
                    tile_valid,
                    elapsed_ms,
                    volume_id,
                    blocks_completed,
                    blocks_total,
                    deficits,
                }
            }
            FbType::Ack => FbMessage::Ack {
                session_tag: r.u16()?,
                commit_seq: r.u8()?,
            },
            FbType::Done => FbMessage::Done {
                session_tag: r.u16()?,
                result: r.u8()?,
                volume_id: r.u8()?,
            },
        };
        if !r.is_empty() {
            return Err(OptransError::FrameDecode(format!(
                "反馈报文尾部多余 {} 字节",
                r.remaining()
            )));
        }
        Ok(msg)
    }
}

/// 编码为剪贴板文本
pub fn encode_text(msg: &FbMessage) -> OptransResult<String> {
    Ok(format!("{}{}", PREFIX, BASE64.encode(msg.encode()?)))
}

/// 从剪贴板文本解码
pub fn decode_text(text: &str) -> OptransResult<FbMessage> {
    let text = text.trim();
    let payload = text
        .strip_prefix(PREFIX)
        .ok_or_else(|| OptransError::InvalidArgument("不是 OPTRANS-FB29 报文".to_string()))?;
    let bytes = BASE64
        .decode(payload)
        .map_err(|e| OptransError::InvalidArgument(format!("反馈 base64 解码失败: {}", e)))?;
    FbMessage::decode(&bytes)
}

/// 写一条反馈到通道
pub fn send(ch: &dyn FeedbackChannel, msg: &FbMessage) -> OptransResult<()> {
    ch.write_text(&encode_text(msg)?)
}

/// 尝试从通道读一条反馈；非 0.29 文本返回 `None`
pub fn try_recv(ch: &dyn FeedbackChannel) -> Option<FbMessage> {
    let text = ch.read_text().ok().flatten()?;
    decode_text(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_roundtrip() {
        let msg = FbMessage::Ready {
            session_tag: 0xCAFE,
            flags: FbMessage::READY_RESUME,
            resume_volume: 1,
            resume_blocks: 12,
            block_bitmap: vec![0b1010_1010, 0b0000_1111],
            max_symbol_size: 65535,
            caps: 0,
        };
        assert_eq!(FbMessage::decode(&msg.encode().unwrap()).unwrap(), msg);
    }

    #[test]
    fn report_roundtrip_with_deficits() {
        let msg = FbMessage::Report {
            session_tag: 7,
            report_seq: 3,
            quality: 88,
            tile_valid: 120,
            elapsed_ms: 500,
            volume_id: 2,
            blocks_completed: 10,
            blocks_total: 12,
            deficits: vec![(3, 5), (9, 1)],
        };
        let bytes = msg.encode().unwrap();
        assert!(bytes.len() <= MAX_MESSAGE_BYTES);
        assert_eq!(FbMessage::decode(&bytes).unwrap(), msg);
    }

    #[test]
    fn stat_ack_done_roundtrip() {
        let stat = FbMessage::Stat {
            probe_id: 2,
            param_fingerprint: 0x1234,
            tile_total: 3,
            tile_valid: 3,
            crc_fail: 0,
            elapsed_ms: 600,
            gray_hist: [1, 2, 3, 4, 5, 6, 7, 8],
        };
        assert_eq!(FbMessage::decode(&stat.encode().unwrap()).unwrap(), stat);

        let ack = FbMessage::Ack {
            session_tag: 9,
            commit_seq: 2,
        };
        assert_eq!(FbMessage::decode(&ack.encode().unwrap()).unwrap(), ack);

        let done = FbMessage::Done {
            session_tag: 9,
            result: 1,
            volume_id: 3,
        };
        assert_eq!(FbMessage::decode(&done.encode().unwrap()).unwrap(), done);
    }

    #[test]
    fn text_roundtrip_and_crc() {
        let msg = FbMessage::Ack {
            session_tag: 1,
            commit_seq: 2,
        };
        let text = encode_text(&msg).unwrap();
        assert!(text.starts_with(PREFIX));
        assert_eq!(decode_text(&text).unwrap(), msg);

        let mut bytes = msg.encode().unwrap();
        bytes[6] ^= 0xFF;
        assert!(FbMessage::decode(&bytes).is_err());
    }
}
