//! 发送端模块（仅 Windows；发送窗口见 `crate::platform::win32::window`）
//!
//! 负责文件读取、编码和窗口显示：
//! - **chunker**: 文件读取、SHA-256 计算、按帧容量分块
//! - **transmit**: 发送编排，包括块级 FEC 编码、帧构建、异步渲染、串行显示
//! - **progress**: 屏上进度条（顶部 UI 带：已发送/总帧数 + 缺口位置）

pub mod chunker;
pub mod progress;
pub mod transmit;

/// 0.29 发送端（握手页 → 探测 → 提交 → RaptorQ 数据）
pub mod run29;
