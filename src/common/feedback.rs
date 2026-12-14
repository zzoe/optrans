//! 带外反馈协议：报文编解码与状态快照
//!
//! 反馈通道承载极窄的"缺口状态"（每 FEC 组还差几个分片），用于把发送端
//! 从开环 FEC 盲发升级成闭环 ARQ。协议与载体解耦：本模块只管二进制报文，
//! 剪贴板/socket 等载体见 platform 层。
//!
//! ## 报文布局
//! - 头 5B: magic(2, "OT") + type(1) + msg_seq(1) + flags(1)
//! - payload: 依类型而定（见下方各结构）
//! - 尾 2B: CRC16/XMODEM，覆盖 header+payload
//!
//! ## 设计要点（状态语义，非命令语义）
//! REPORT 是"当前还缺哪些组"的全量快照，不是"请重传第 N 组"的命令。
//! 接收端用 [`FeedbackSnapshot`] 覆盖写：重复/乱序/晚到/丢失都无害，只取
//! report_seq 最大的一份。这是降低反馈实时性依赖的关键——见
//! `docs/FEEDBACK_PROTOCOL.md` §5.1。

use super::crc::crc16_xmodem;
use super::error::{OptransError, OptransResult};

/// 报文魔数 "OT"（Optrans）
pub const FEEDBACK_MAGIC: u16 = 0x4F54;
/// 协议版本
pub const FEEDBACK_VERSION: u8 = 1;
/// 头长度（字节）
const HEADER_LEN: usize = 5;
/// CRC 尾长度（字节）
const CRC_LEN: usize = 2;

/// 报文类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FeedbackType {
    /// 缺口状态报告（接收端 → 发送端，核心）
    Report = 0x01,
    /// 传输结果确认（接收端 → 发送端）
    Done = 0x03,
    /// 能力握手（接收端 → 发送端）
    Hello = 0x04,
    /// 速率建议（发送端 → 接收端，保留）
    Rate = 0x05,
}

impl FeedbackType {
    fn from_u8(v: u8) -> OptransResult<Self> {
        match v {
            0x01 => Ok(Self::Report),
            0x03 => Ok(Self::Done),
            0x04 => Ok(Self::Hello),
            0x05 => Ok(Self::Rate),
            _ => Err(OptransError::InvalidArgument(format!(
                "未知反馈报文类型: 0x{:02X}",
                v
            ))),
        }
    }
}

/// 单个 FEC 组的缺口
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeficitEntry {
    /// FEC 组号
    pub group_idx: u16,
    /// 还差几个分片才能恢复（0 不在线上出现，但快照清空时会用空 vec 表示）
    pub deficit: u8,
}

/// DONE 结果码
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DoneResult {
    /// SHA-256 校验通过，文件完整
    Ok = 0,
    /// 传输失败（缺口无法恢复）
    Fail = 1,
}

/// 反馈报文
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedbackMsg {
    /// 缺口状态报告
    Report {
        session_id: u32,
        report_seq: u16,
        window_ok: u16,
        window_total: u16,
        quality: u8,
        deficits: Vec<DeficitEntry>,
    },
    /// 传输结果
    Done {
        session_id: u32,
        result: DoneResult,
    },
    /// 能力握手
    Hello {
        version: u8,
        caps: u16,
        max_bps: u16,
        rtt_ms: u16,
    },
    /// 速率建议
    Rate {
        epoch: u8,
        interval_ms: u16,
    },
}

impl FeedbackMsg {
    /// 报文类型
    pub fn msg_type(&self) -> FeedbackType {
        match self {
            Self::Report { .. } => FeedbackType::Report,
            Self::Done { .. } => FeedbackType::Done,
            Self::Hello { .. } => FeedbackType::Hello,
            Self::Rate { .. } => FeedbackType::Rate,
        }
    }

    /// 会话标识（HELLO/RATE 无会话，返回 None）
    pub fn session_id(&self) -> Option<u32> {
        match self {
            Self::Report { session_id, .. } | Self::Done { session_id, .. } => Some(*session_id),
            _ => None,
        }
    }

    /// 编码为字节（含头与 CRC）
    pub fn to_bytes(&self, msg_seq: u8) -> Vec<u8> {
        let mut buf = Vec::with_capacity(HEADER_LEN + 64 + CRC_LEN);
        // 头
        buf.extend_from_slice(&FEEDBACK_MAGIC.to_le_bytes());
        buf.push(self.msg_type() as u8);
        buf.push(msg_seq);
        buf.push(0u8); // flags: bit0=need_ack，P0 不用
        // payload
        match self {
            Self::Report {
                session_id,
                report_seq,
                window_ok,
                window_total,
                quality,
                deficits,
            } => {
                buf.extend_from_slice(&session_id.to_le_bytes());
                buf.extend_from_slice(&report_seq.to_le_bytes());
                buf.extend_from_slice(&window_ok.to_le_bytes());
                buf.extend_from_slice(&window_total.to_le_bytes());
                buf.push(*quality);
                buf.push(deficits.len() as u8);
                for d in deficits {
                    buf.extend_from_slice(&d.group_idx.to_le_bytes());
                    buf.push(d.deficit);
                }
            }
            Self::Done { session_id, result } => {
                buf.extend_from_slice(&session_id.to_le_bytes());
                buf.push(*result as u8);
            }
            Self::Hello {
                version,
                caps,
                max_bps,
                rtt_ms,
            } => {
                buf.push(*version);
                buf.extend_from_slice(&caps.to_le_bytes());
                buf.extend_from_slice(&max_bps.to_le_bytes());
                buf.extend_from_slice(&rtt_ms.to_le_bytes());
            }
            Self::Rate { epoch, interval_ms } => {
                buf.push(*epoch);
                buf.extend_from_slice(&interval_ms.to_le_bytes());
            }
        }
        // CRC 尾
        let crc = crc16_xmodem(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());
        buf
    }

    /// 从字节解码（校验 magic 与 CRC）
    pub fn from_bytes(bytes: &[u8]) -> OptransResult<Self> {
        if bytes.len() < HEADER_LEN + CRC_LEN {
            return Err(OptransError::InvalidArgument(format!(
                "反馈报文太短: {} bytes",
                bytes.len()
            )));
        }
        let (body, crc_bytes) = bytes.split_at(bytes.len() - CRC_LEN);
        let expected_crc = crc16_xmodem(body);
        let actual_crc = u16::from_le_bytes([crc_bytes[0], crc_bytes[1]]);
        if expected_crc != actual_crc {
            return Err(OptransError::InvalidArgument(format!(
                "反馈报文 CRC 不匹配: 期望 0x{:04X}, 实际 0x{:04X}",
                expected_crc, actual_crc
            )));
        }

        let magic = u16::from_le_bytes([body[0], body[1]]);
        if magic != FEEDBACK_MAGIC {
            return Err(OptransError::InvalidArgument(format!(
                "反馈报文 magic 错误: 0x{:04X}",
                magic
            )));
        }
        let msg_type = FeedbackType::from_u8(body[2])?;
        let payload = &body[HEADER_LEN..];

        match msg_type {
            FeedbackType::Report => {
                if payload.len() < 12 {
                    return Err(OptransError::InvalidArgument(
                        "REPORT payload 不足 12 bytes".into(),
                    ));
                }
                let session_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                let report_seq = u16::from_le_bytes(payload[4..6].try_into().unwrap());
                let window_ok = u16::from_le_bytes(payload[6..8].try_into().unwrap());
                let window_total = u16::from_le_bytes(payload[8..10].try_into().unwrap());
                let quality = payload[10];
                let groups_len = payload[11] as usize;
                let need = 12 + groups_len * 3;
                if payload.len() != need {
                    return Err(OptransError::InvalidArgument(format!(
                        "REPORT deficits 长度不符: groups_len={}, payload={}, 期望 {}",
                        groups_len,
                        payload.len(),
                        need
                    )));
                }
                let mut deficits = Vec::with_capacity(groups_len);
                for i in 0..groups_len {
                    let off = 12 + i * 3;
                    deficits.push(DeficitEntry {
                        group_idx: u16::from_le_bytes(payload[off..off + 2].try_into().unwrap()),
                        deficit: payload[off + 2],
                    });
                }
                Ok(Self::Report {
                    session_id,
                    report_seq,
                    window_ok,
                    window_total,
                    quality,
                    deficits,
                })
            }
            FeedbackType::Done => {
                if payload.len() != 5 {
                    return Err(OptransError::InvalidArgument(format!(
                        "DONE payload 应为 5 bytes, 实际 {}",
                        payload.len()
                    )));
                }
                let session_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                let result = match payload[4] {
                    0 => DoneResult::Ok,
                    1 => DoneResult::Fail,
                    v => {
                        return Err(OptransError::InvalidArgument(format!(
                            "未知 DONE 结果码: {}",
                            v
                        )));
                    }
                };
                Ok(Self::Done { session_id, result })
            }
            FeedbackType::Hello => {
                if payload.len() != 7 {
                    return Err(OptransError::InvalidArgument(format!(
                        "HELLO payload 应为 7 bytes, 实际 {}",
                        payload.len()
                    )));
                }
                Ok(Self::Hello {
                    version: payload[0],
                    caps: u16::from_le_bytes(payload[1..3].try_into().unwrap()),
                    max_bps: u16::from_le_bytes(payload[3..5].try_into().unwrap()),
                    rtt_ms: u16::from_le_bytes(payload[5..7].try_into().unwrap()),
                })
            }
            FeedbackType::Rate => {
                if payload.len() != 3 {
                    return Err(OptransError::InvalidArgument(format!(
                        "RATE payload 应为 3 bytes, 实际 {}",
                        payload.len()
                    )));
                }
                Ok(Self::Rate {
                    epoch: payload[0],
                    interval_ms: u16::from_le_bytes(payload[1..3].try_into().unwrap()),
                })
            }
        }
    }
}

/// 反馈状态快照（发送端侧）
///
/// 由反馈线程覆盖写，发送循环在检查点读取。语义：只接受 report_seq 严格更大
/// 的 REPORT，丢弃旧快照（旧缺口更大，误用会重传已恢复的组）。
#[derive(Debug, Clone)]
pub struct FeedbackSnapshot {
    session_id: Option<u32>,
    report_seq: u16,
    deficits: Vec<DeficitEntry>,
    quality: u8,
    done: Option<DoneResult>,
    /// 已接受过有效 REPORT
    has_report: bool,
}

impl Default for FeedbackSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

impl FeedbackSnapshot {
    pub fn new() -> Self {
        Self {
            session_id: None,
            report_seq: 0,
            deficits: Vec::new(),
            quality: 100,
            done: None,
            has_report: false,
        }
    }

    /// 摄入一条报文，返回是否真正更新了状态
    ///
    /// - REPORT：仅当 seq 严格大于当前、且 session_id 匹配（首次自动绑定）时接受
    /// - DONE：仅当 session_id 匹配时接受
    pub fn ingest(&mut self, msg: &FeedbackMsg) -> bool {
        match msg {
            FeedbackMsg::Report {
                session_id,
                report_seq,
                quality,
                deficits,
                ..
            } => {
                // session_id 绑定：首次收到 REPORT 时锁定会话
                if let Some(bound) = self.session_id {
                    if *session_id != bound {
                        return false;
                    }
                } else {
                    self.session_id = Some(*session_id);
                }
                // seq 单调：丢弃旧快照与重复
                if self.has_report && *report_seq <= self.report_seq {
                    return false;
                }
                self.report_seq = *report_seq;
                self.deficits = deficits.clone();
                self.quality = *quality;
                self.has_report = true;
                true
            }
            FeedbackMsg::Done { session_id, result } => {
                if let Some(bound) = self.session_id {
                    if *session_id != bound {
                        return false;
                    }
                }
                self.done = Some(*result);
                true
            }
            // HELLO/RATE 不进入快照状态
            _ => false,
        }
    }

    /// 绑定的会话标识
    pub fn session_id(&self) -> Option<u32> {
        self.session_id
    }

    /// 当前报告序号
    pub fn report_seq(&self) -> u16 {
        self.report_seq
    }

    /// 链路质量（0-100）
    pub fn quality(&self) -> u8 {
        self.quality
    }

    /// 是否仍有缺口
    pub fn has_deficits(&self) -> bool {
        !self.deficits.is_empty()
    }

    /// 当前缺口快照（只读）
    pub fn deficits(&self) -> &[DeficitEntry] {
        &self.deficits
    }

    /// 传输结果（若已收到 DONE）
    pub fn done(&self) -> Option<DoneResult> {
        self.done
    }

    /// 缺口是否已清空（收到过 REPORT 且 deficits 为空）
    pub fn is_clean(&self) -> bool {
        self.has_report && self.deficits.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report(seq: u16, deficits: Vec<DeficitEntry>) -> FeedbackMsg {
        FeedbackMsg::Report {
            session_id: 0xDEADBEEF,
            report_seq: seq,
            window_ok: 90,
            window_total: 100,
            quality: 90,
            deficits,
        }
    }

    #[test]
    fn report_roundtrip() {
        let msg = sample_report(
            7,
            vec![
                DeficitEntry {
                    group_idx: 0,
                    deficit: 3,
                },
                DeficitEntry {
                    group_idx: 12,
                    deficit: 1,
                },
            ],
        );
        let bytes = msg.to_bytes(42);
        let decoded = FeedbackMsg::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn done_roundtrip() {
        let msg = FeedbackMsg::Done {
            session_id: 0x12345678,
            result: DoneResult::Ok,
        };
        let bytes = msg.to_bytes(1);
        assert_eq!(FeedbackMsg::from_bytes(&bytes).unwrap(), msg);
    }

    #[test]
    fn hello_rate_roundtrip() {
        let hello = FeedbackMsg::Hello {
            version: 1,
            caps: 3,
            max_bps: 300,
            rtt_ms: 120,
        };
        assert_eq!(FeedbackMsg::from_bytes(&hello.to_bytes(0)).unwrap(), hello);
        let rate = FeedbackMsg::Rate {
            epoch: 2,
            interval_ms: 200,
        };
        assert_eq!(FeedbackMsg::from_bytes(&rate.to_bytes(0)).unwrap(), rate);
    }

    #[test]
    fn crc_mismatch_rejected() {
        let msg = sample_report(1, vec![]);
        let mut bytes = msg.to_bytes(1);
        bytes[10] ^= 0xFF; // 翻转 payload 一位
        assert!(FeedbackMsg::from_bytes(&bytes).is_err());
    }

    #[test]
    fn bad_magic_rejected() {
        let msg = sample_report(1, vec![]);
        let mut bytes = msg.to_bytes(1);
        bytes[0] = 0x00;
        bytes[1] = 0x00;
        // 重算 CRC 让 magic 成为唯一错误
        let crc_len = bytes.len() - 2;
        let crc = crc16_xmodem(&bytes[..crc_len]);
        bytes[crc_len..].copy_from_slice(&crc.to_le_bytes());
        assert!(FeedbackMsg::from_bytes(&bytes).is_err());
    }

    #[test]
    fn truncated_rejected() {
        assert!(FeedbackMsg::from_bytes(&[0x54, 0x4F, 0x01]).is_err());
    }

    #[test]
    fn report_payload_length_mismatch_rejected() {
        let msg = sample_report(
            1,
            vec![DeficitEntry {
                group_idx: 0,
                deficit: 1,
            }],
        );
        let mut bytes = msg.to_bytes(1);
        // 删掉一个 deficit 的字节但保留 CRC 结构 → 重算 CRC 后长度不符
        bytes.truncate(bytes.len() - 2 - 3);
        let crc = crc16_xmodem(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        assert!(FeedbackMsg::from_bytes(&bytes).is_err());
    }

    #[test]
    fn snapshot_seq_monotonic() {
        let mut snap = FeedbackSnapshot::new();
        let m1 = sample_report(
            5,
            vec![DeficitEntry {
                group_idx: 0,
                deficit: 2,
            }],
        );
        assert!(snap.ingest(&m1));
        assert_eq!(snap.report_seq(), 5);
        assert!(snap.has_deficits());

        // 旧 seq 与重复 seq 都被丢弃
        let old = sample_report(4, vec![]);
        assert!(!snap.ingest(&old));
        let dup = sample_report(5, vec![]);
        assert!(!snap.ingest(&dup));
        assert_eq!(snap.report_seq(), 5);
        assert!(snap.has_deficits()); // 未被空快照覆盖

        // 新 seq 的空快照接受 → 清空
        let clean = sample_report(6, vec![]);
        assert!(snap.ingest(&clean));
        assert!(snap.is_clean());
    }

    #[test]
    fn snapshot_session_binding() {
        let mut snap = FeedbackSnapshot::new();
        assert!(snap.ingest(&sample_report(1, vec![])));
        assert_eq!(snap.session_id(), Some(0xDEADBEEF));
        // 不同会话的报文被拒
        let other = FeedbackMsg::Report {
            session_id: 0x00000001,
            report_seq: 2,
            window_ok: 0,
            window_total: 0,
            quality: 0,
            deficits: vec![],
        };
        assert!(!snap.ingest(&other));
    }

    #[test]
    fn snapshot_done() {
        let mut snap = FeedbackSnapshot::new();
        snap.ingest(&sample_report(1, vec![]));
        let done = FeedbackMsg::Done {
            session_id: 0xDEADBEEF,
            result: DoneResult::Ok,
        };
        assert!(snap.ingest(&done));
        assert_eq!(snap.done(), Some(DoneResult::Ok));
    }
}
