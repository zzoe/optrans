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
}

impl FeedbackChannel for MacClipboardChannel {
    fn write_text(&self, text: &str) -> OptransResult<()> {
        Self::write_with("pbcopy", text)
    }

    fn read_text(&self) -> OptransResult<Option<String>> {
        let output = Command::new("pbpaste")
            .output()
            .map_err(|e| OptransError::Platform(format!("执行 pbpaste 失败: {}", e)))?;
        if !output.status.success() {
            return Err(OptransError::Platform(format!(
                "pbpaste 退出码 {:?}",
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
}
