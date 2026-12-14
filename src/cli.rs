//! CLI 参数定义
//!
//! 用户仅需指定 send/receive + 文件路径。
//! 大多数调优参数（模块像素、帧间隔等）为程序内部常量；
//! 灰度级数可按显示链路质量调整（`send --gray-levels`）。

use clap::{Parser, Subcommand};

/// optrans（Optical Transfer）— 通过屏幕视觉编码传输文件
#[derive(Parser, Debug)]
#[command(name = "optrans", version, about = "通过屏幕视觉编码在远程桌面两端传输文件")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// 发送文件：将文件编码为视觉帧并通过全屏窗口显示
    Send {
        /// 待发送的文件路径
        path: std::path::PathBuf,
        /// 灰度级数（2/4/8/16）。经远程桌面/视频编码传输时用 8：
        /// 实测级距 24 可稳定解码，16 级的级距仅 12，与视频编码的量化步长
        /// 同量级，会被抹平导致每帧都卡在 RS 纠错上限边缘。
        /// 本地显示器直连可用 16（帧数最少）。
        #[arg(long, default_value_t = crate::common::constants::GRAY_LEVELS_DEFAULT)]
        gray_levels: u32,
        /// 每帧驻留毫秒数（默认 100）。远程桌面客户端画完一整屏需要时间，
        /// 实测 3420×2224 客户区下约 79% 的截图落在绘制中途（格式信息/载荷
        /// 撕裂），10fps 只有约 21% 的截图可用；拉到 200~300ms 可让每帧
        /// 完整呈现，解码成功率接近 100%。本地直连显示器保持默认即可。
        #[arg(long, default_value_t = crate::common::constants::FRAME_INTERVAL_MS,
              value_parser = clap::value_parser!(u64).range(20..=5000))]
        frame_interval_ms: u64,
        /// 启用带外反馈（剪贴板重定向）：接收端回报缺口，发送端按需重传 parity。
        /// 仅 Windows 发送端支持；反馈会占用剪贴板。
        #[arg(long, default_value_t = false)]
        feedback: bool,
        /// EOT 后等待反馈/重传的超时（毫秒）。默认 30000（ARQ 需多轮重传+反馈回落）。
        #[arg(long, default_value_t = 30000)]
        feedback_timeout_ms: u64,
    },
    /// 接收文件：从全屏截取视觉帧并解码复原文件
    Receive {
        /// 输出文件路径（可选；不指定时从发送端元数据解析文件名）
        output: Option<std::path::PathBuf>,
        /// 启用带外反馈：把缺口快照/结果写入本机剪贴板供远程发送端读取。
        /// Windows 与 macOS 均支持；会占用剪贴板。
        #[arg(long, default_value_t = false)]
        feedback: bool,
        /// 每收到 N 个新帧上报一次缺口快照。默认 8。
        #[arg(long, default_value_t = 8)]
        feedback_interval: usize,
        /// 收到 EOT 后等待重传至文件完整的超时（毫秒）。默认 30000。
        #[arg(long, default_value_t = 30000)]
        feedback_timeout_ms: u64,
    },
}

/// 解析 CLI 并返回子命令枚举
pub fn parse_command() -> Command {
    Cli::parse().command
}
