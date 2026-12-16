//! CLI 参数定义
//!
//! 用户仅需指定 send/receive + 文件路径。
//! 模块像素、灰度级数等可按显示链路质量调整（`send --module-pixels`、
//! `send --gray-levels`），其余调优参数为程序内部常量。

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
        /// 每模块像素数（默认 4）。远程桌面链路若做了客户端缩放，可试 3 或 2
        /// 换取更高容量的帧（接收端会从 finder 自动估算，无需同步参数）。
        #[arg(long, default_value_t = crate::common::constants::MODULE_PIXELS_DEFAULT,
              value_parser = clap::value_parser!(u32).range(2..=16))]
        module_pixels: u32,
        /// 每帧驻留毫秒数（默认 200）。远程桌面客户端画完一整屏需要时间，
        /// 实测 3420×2224 客户区下 100ms(10fps) 仅约 21% 截图可用；
        /// 200ms 时格式信息失败 0/2500、接近 100% 可解。启用 --feedback 后
        /// 发送端还会据此往下试探（下限约 120ms）自动逼近拐点。
        /// 本地直连显示器可显式降到 50~100 提速。
        #[arg(long, default_value_t = crate::common::constants::FRAME_INTERVAL_MS,
              value_parser = clap::value_parser!(u64).range(20..=5000))]
        frame_interval_ms: u64,
        /// 启用带外反馈（剪贴板重定向）：接收端回报缺口，发送端按需重传数据块。
        /// 默认开启——发送端会停在元数据页等待接收端确认后再传输，
        /// 因此谁先打开都能正确工作。用 --no-feedback 关闭。
        /// 仅 Windows 发送端支持；反馈会占用剪贴板。
        #[arg(long, default_value_t = true)]
        feedback: bool,
        /// 关闭带外反馈（默认开启）。关闭后发送端无法确认接收端已收到元数据，
        /// 会改为短暂驻留后盲发。
        #[arg(long = "no-feedback")]
        no_feedback: bool,
        /// 每组实际发送的 FEC 校验分片数（≤ 默认 m）。不指定时：反馈模式给 16，
        /// 否则给全量 m。反馈模式下 ARQ 可补缺口，16 个 parity 已足够覆盖实测
        /// 2~5 块的组缺口，却少发大量空口帧。
        #[arg(long)]
        fec_parity: Option<u16>,
        /// EOT 后等待反馈/重传的超时（毫秒）。默认 30000（ARQ 需多轮重传+反馈回落）。
        #[arg(long, default_value_t = 30000)]
        feedback_timeout_ms: u64,
    },
    /// 接收文件：从全屏截取视觉帧并解码复原文件
    Receive {
        /// 输出文件路径（可选；不指定时从发送端元数据解析文件名）
        output: Option<std::path::PathBuf>,
        /// 启用带外反馈：把缺口快照/结果写入本机剪贴板供远程发送端读取。
        /// 默认开启；用 --no-feedback 关闭。会占用剪贴板。
        #[arg(long, default_value_t = true)]
        feedback: bool,
        /// 关闭带外反馈（默认开启）。
        #[arg(long = "no-feedback")]
        no_feedback: bool,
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
