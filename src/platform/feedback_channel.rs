//! 反馈载体抽象：剪贴板通道
//!
//! 反馈通道与主光学通道物理分离——走 Horizon 的剪贴板重定向
//! （MKS VChan 上的 Clipboard 插件）。报文以 base64 文本承载，带固定前缀
//! 以便从剪贴板里识别 optrans 报文，忽略用户自己的文本。
//!
//! ## 角色
//! - 接收端（本机）：只 [`FeedbackChannel::send`] REPORT / DONE
//! - 发送端（远程 VM）：只 [`FeedbackChannel::try_recv`] 解析并更新快照
//!
//! ## 文本格式
//! `OPTRANS-FB:<base64(msg_bytes)>`，单行。前缀让双方能区分反馈报文
//! 与普通剪贴板内容——读到的文本若不匹配前缀则忽略，不报错。

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::common::error::{OptransError, OptransResult};
#[cfg(test)]
use crate::common::feedback::FEEDBACK_VERSION;
use crate::common::feedback::FeedbackMsg;

/// 反馈通道配置（CLI → 引擎/发送端）
#[derive(Debug, Clone, Copy)]
pub struct FeedbackConfig {
    /// 每收到 N 个新帧上报一次缺口快照（帧驱动周期，P0 标定项）
    pub report_interval_frames: usize,
    /// EOT 后等待重传/确认的超时（毫秒），即反馈的实时性预算
    pub wait_timeout_ms: u64,
}

impl Default for FeedbackConfig {
    fn default() -> Self {
        Self {
            report_interval_frames: 8,
            wait_timeout_ms: 15_000,
        }
    }
}

/// 反馈报文剪贴板前缀
pub const FEEDBACK_PREFIX: &str = "OPTRANS-FB:";
/// 发送端msg_seq（P0 固定 0；协议已支持滚动，后续握手可协商）
const MSG_SEQ: u8 = 0;

/// 剪贴板反馈通道
pub trait FeedbackChannel {
    /// 写入一条反馈报文（接收端用）
    fn send(&self, msg: &FeedbackMsg) -> OptransResult<()> {
        let text = encode_feedback(msg)?;
        self.write_text(&text)
    }

    /// 读取并解析一条反馈报文（发送端用）
    ///
    /// 返回 `Ok(None)` 表示剪贴板里没有有效 optrans 报文（空/用户文本/解析失败）。
    /// 载体层不因普通文本报错——剪贴板是全局共享资源。
    fn try_recv(&self) -> OptransResult<Option<FeedbackMsg>> {
        let text = match self.read_text()? {
            Some(t) => t,
            None => return Ok(None),
        };
        Ok(decode_feedback(&text).ok())
    }

    /// 载体原语：写文本到剪贴板
    fn write_text(&self, text: &str) -> OptransResult<()>;
    /// 载体原语：从剪贴板读文本（None = 空剪贴板）
    fn read_text(&self) -> OptransResult<Option<String>>;
}

/// 把报文编码成剪贴板文本
pub fn encode_feedback(msg: &FeedbackMsg) -> OptransResult<String> {
    let bytes = msg.to_bytes(MSG_SEQ);
    Ok(format!("{}{}", FEEDBACK_PREFIX, BASE64.encode(&bytes)))
}

/// 从剪贴板文本解码报文
///
/// - 不匹配前缀 → Err(InvalidArgument)（调用方 `try_recv` 会转成 None）
/// - base64 / CRC / magic 错误 → Err
pub fn decode_feedback(text: &str) -> OptransResult<FeedbackMsg> {
    let text = text.trim();
    let payload = text.strip_prefix(FEEDBACK_PREFIX).ok_or_else(|| {
        OptransError::InvalidArgument("剪贴板文本无 OPTRANS-FB 前缀，非反馈报文".into())
    })?;
    let bytes = BASE64
        .decode(payload)
        .map_err(|e| OptransError::InvalidArgument(format!("反馈报文 base64 解码失败: {}", e)))?;
    FeedbackMsg::from_bytes(&bytes)
}

/// 当前平台的剪贴板通道（编译期选择具体载体）
#[derive(Debug, Clone, Copy)]
pub enum ClipboardChannel {
    #[cfg(target_os = "windows")]
    Win(crate::platform::win32::clipboard::WinClipboardChannel),
    #[cfg(target_os = "macos")]
    Mac(crate::platform::macos::clipboard::MacClipboardChannel),
}

impl ClipboardChannel {
    /// 构造当前编译平台的剪贴板通道
    pub fn default_for_platform() -> Self {
        #[cfg(target_os = "windows")]
        {
            ClipboardChannel::Win(crate::platform::win32::clipboard::WinClipboardChannel)
        }
        #[cfg(target_os = "macos")]
        {
            ClipboardChannel::Mac(crate::platform::macos::clipboard::MacClipboardChannel)
        }
    }
}

impl FeedbackChannel for ClipboardChannel {
    fn write_text(&self, text: &str) -> OptransResult<()> {
        match self {
            #[cfg(target_os = "windows")]
            Self::Win(c) => c.write_text(text),
            #[cfg(target_os = "macos")]
            Self::Mac(c) => c.write_text(text),
        }
    }
    fn read_text(&self) -> OptransResult<Option<String>> {
        match self {
            #[cfg(target_os = "windows")]
            Self::Win(c) => c.read_text(),
            #[cfg(target_os = "macos")]
            Self::Mac(c) => c.read_text(),
        }
    }
}

/// 空载体：读写均为空，用于未启用反馈时（降级路径）
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopFeedbackChannel;

impl FeedbackChannel for NoopFeedbackChannel {
    fn write_text(&self, _text: &str) -> OptransResult<()> {
        Ok(())
    }
    fn read_text(&self) -> OptransResult<Option<String>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::feedback::DeficitEntry;

    #[test]
    fn encode_decode_roundtrip() {
        let msg = FeedbackMsg::Report {
            session_id: 0xCAFEBABE,
            report_seq: 9,
            window_ok: 88,
            window_total: 100,
            quality: 88,
            deficits: vec![DeficitEntry {
                group_idx: 3,
                deficit: 2,
            }],
            missing: vec![0b0000_0011],
        };
        let text = encode_feedback(&msg).unwrap();
        assert!(text.starts_with(FEEDBACK_PREFIX));
        assert_eq!(decode_feedback(&text).unwrap(), msg);
    }

    #[test]
    fn decode_ignores_plain_text() {
        assert!(decode_feedback("hello world").is_err());
        assert!(decode_feedback("").is_err());
        assert!(decode_feedback("OPTRANS-FB-not-valid-base64!!!").is_err());
    }

    #[test]
    fn decode_handles_whitespace() {
        let msg = FeedbackMsg::Done {
            session_id: 1,
            result: crate::common::feedback::DoneResult::Ok,
        };
        let text = format!("  {}\n", encode_feedback(&msg).unwrap());
        assert_eq!(decode_feedback(&text).unwrap(), msg);
    }

    #[test]
    fn noop_channel_roundtrip() {
        let ch = NoopFeedbackChannel;
        let msg = FeedbackMsg::Done {
            session_id: 1,
            result: crate::common::feedback::DoneResult::Fail,
        };
        ch.send(&msg).unwrap();
        assert!(ch.try_recv().unwrap().is_none());
    }

    #[test]
    fn version_constant_sane() {
        assert_eq!(FEEDBACK_VERSION, 1);
    }
}
