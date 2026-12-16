//! macOS 剪贴板载体（pbcopy / pbpaste）
//!
//! 用系统自带子进程读写剪贴板，零 AppKit FFI、零剪贴板权限依赖
//! （已实测：本机 pbcopy 写入可被 Horizon 桌面内粘贴）。
//!
//! pbpaste 在剪贴板为空时会输出空串并返回 0，无法区分"空"与"空字符串"，
//! 但反馈通道只认 OPTRANS-FB 前缀，空串自然被忽略，故无需区分。

use std::io::Write;
use std::process::{Command, Stdio};

use crate::common::error::{OptransError, OptransResult};
use crate::platform::feedback_channel::FeedbackChannel;

/// macOS 剪贴板通道
#[derive(Debug, Clone, Copy, Default)]
pub struct MacClipboardChannel;

impl MacClipboardChannel {
    fn write_with(cmd: &str, text: &str) -> OptransResult<()> {
        let mut child = Command::new(cmd)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| OptransError::Platform(format!("启动 {} 失败: {}", cmd, e)))?;
        if let Some(stdin) = child.stdin.as_mut() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|e| OptransError::Platform(format!("写入 {} 失败: {}", cmd, e)))?;
        }
        let status = child
            .wait()
            .map_err(|e| OptransError::Platform(format!("等待 {} 失败: {}", cmd, e)))?;
        if !status.success() {
            return Err(OptransError::Platform(format!(
                "{} 退出码 {:?}",
                cmd,
                status.code()
            )));
        }
        Ok(())
    }

    /// 读取剪贴板文本（空串归一为 None）
    fn read_with(cmd: &str) -> OptransResult<Option<String>> {
        let output = Command::new(cmd)
            .output()
            .map_err(|e| OptransError::Platform(format!("执行 {} 失败: {}", cmd, e)))?;
        if !output.status.success() {
            return Err(OptransError::Platform(format!(
                "{} 退出码 {:?}",
                cmd,
                output.status.code()
            )));
        }
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        if text.is_empty() {
            Ok(None)
        } else {
            Ok(Some(text))
        }
    }

    /// 写入并回读校验，不一致时重试（首次 + 最多 2 次重试）
    ///
    /// 剪贴板重定向链路上写入偶发未同步到远端（回读到旧内容/空内容），
    /// 单次写不可靠。失败必须报错而非静默忽略：丢一份关键报文会让发送端
    /// 白等整个超时窗口。
    fn write_verified(text: &str) -> OptransResult<()> {
        const MAX_ATTEMPTS: usize = 3;
        let mut last_err = String::new();
        for attempt in 1..=MAX_ATTEMPTS {
            match Self::write_with("pbcopy", text) {
                Ok(()) => match Self::read_with("pbpaste") {
                    Ok(Some(got)) if got == text => return Ok(()),
                    Ok(other) => {
                        last_err = format!(
                            "回读内容不一致（期望 {} 字节，实际 {} 字节）",
                            text.len(),
                            other.as_ref().map(|s| s.len()).unwrap_or(0)
                        )
                    }
                    Err(e) => last_err = format!("回读失败: {}", e),
                },
                Err(e) => last_err = format!("写入失败: {}", e),
            }
            if attempt < MAX_ATTEMPTS {
                log::debug!(
                    "剪贴板写入未确认（第 {}/{} 次）: {}，重试",
                    attempt,
                    MAX_ATTEMPTS,
                    last_err
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        Err(OptransError::Platform(format!(
            "pbcopy 写入未能确认（共 {} 次）: {}",
            MAX_ATTEMPTS, last_err
        )))
    }
}

impl FeedbackChannel for MacClipboardChannel {
    fn write_text(&self, text: &str) -> OptransResult<()> {
        Self::write_verified(text)
    }

    fn read_text(&self) -> OptransResult<Option<String>> {
        Self::read_with("pbpaste")
    }
}
