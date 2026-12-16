//! CLI 参数定义（0.29）
//!
//! 零参数即可用：`optrans send <file>` / `optrans receive`。
//! 所有调优参数都显示在 `--help` 中，默认 `auto/None` 交给探测与自适应。

use clap::{Parser, Subcommand};

/// optrans（Optical Transfer）— 通过屏幕视觉编码传输文件
#[derive(Parser, Debug)]
#[command(
    name = "optrans",
    version,
    about = "通过屏幕视觉编码在远程桌面两端传输文件"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

fn gray_levels_parser() -> clap::builder::ValueParser {
    clap::builder::ValueParser::new(|s: &str| -> Result<u32, String> {
        let v: u32 = s.parse().map_err(|_| format!("不是数字: {}", s))?;
        if matches!(v, 2 | 4 | 8 | 16) {
            Ok(v)
        } else {
            Err("灰度级数只支持 2/4/8/16".to_string())
        }
    })
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// 发送文件：循环显示握手页，收到接收端就绪后探测并发送
    Send {
        /// 待发送的文件路径
        path: std::path::PathBuf,
        /// 每模块像素数。默认自动探测（4/3/2）；指定后跳过该项探测。
        /// 远程桌面客户区缩放时，3px 往往比 4px 更快。
        #[arg(long, value_parser = clap::value_parser!(u32).range(2..=16))]
        module_pixels: Option<u32>,
        /// 灰度级数。默认自动探测（4/8/16）；指定后跳过该项探测。
        /// 经视频编码链路时 8 级通常最稳；本机直连可试 16 级。
        #[arg(long, value_parser = gray_levels_parser())]
        gray_levels: Option<u32>,
        /// 每帧驻留毫秒数。默认 200，启用反馈后按丢帧率自适应（60–1000）。
        #[arg(long, value_parser = clap::value_parser!(u64).range(20..=5000))]
        frame_interval_ms: Option<u64>,
        /// RaptorQ 符号大小（字节）。默认按帧容量自动选择 8192/16384/32768/65535。
        #[arg(long, value_parser = clap::value_parser!(u16).range(512..=65535))]
        symbol_size: Option<u16>,
        /// 分卷大小（字节）。默认 64 MiB；每卷源块数必须 ≤255。
        /// 增大分卷会提高单块内存峰值（约 2× 分卷大小）。
        #[arg(long, value_parser = clap::value_parser!(u64).range(1 << 20..=(1u64 << 62)))]
        volume_size: Option<u64>,
        /// 探测策略：auto（默认，小文件跳过全量探测）/ off（用默认参数）/ p1（只探测分辨率）。
        #[arg(long, value_name = "auto|off|p1", default_value = "auto")]
        probe: String,
        /// 启用断点续传（默认开启）。接收端把进度保存到 `<输出>.optrans-resume`。
        #[arg(long, default_value_t = true)]
        resume: bool,
        /// 关闭断点续传。
        #[arg(long = "no-resume")]
        no_resume: bool,
        /// 启用剪贴板反馈（默认开启）。反馈会占用剪贴板。
        #[arg(long, default_value_t = true)]
        feedback: bool,
        /// 关闭剪贴板反馈（不推荐：发送端将无法确认接收端就绪）。
        #[arg(long = "no-feedback")]
        no_feedback: bool,
        /// 每 N 个数据帧回报一次进度（默认 8）。
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=512))]
        report_interval: Option<u16>,
        /// 等待接收端就绪/确认的总超时（毫秒）。0 表示一直等待（默认 0）。
        #[arg(long, value_parser = clap::value_parser!(u64).range(0..=86_400_000))]
        timeout_ms: Option<u64>,
        /// 预留：UDP 反馈地址（如 192.168.1.2:47029）。beta.1 仅剪贴板可用。
        #[arg(long)]
        udp: Option<String>,
    },
    /// 接收文件：截屏解码视觉帧并复原文件
    Receive {
        /// 输出文件路径（可选；不指定时使用发送端文件名，冲突自动加 .1/.2）
        output: Option<std::path::PathBuf>,
        /// 强制按指定模块像素解码（默认从 finder 几何自动估算）。
        #[arg(long, value_parser = clap::value_parser!(u32).range(2..=16))]
        module_pixels: Option<u32>,
        /// 强制按指定灰度级解码（默认读取发送端提交参数）。
        #[arg(long, value_parser = gray_levels_parser())]
        gray_levels: Option<u32>,
        /// 强制按指定符号大小解码（压过发送端提交值，仅调试用）。
        #[arg(long, value_parser = clap::value_parser!(u16).range(512..=65535))]
        symbol_size: Option<u16>,
        /// 分卷大小覆盖（续传匹配用，默认取发送端握手值）。
        #[arg(long, value_parser = clap::value_parser!(u64).range(1 << 20..=(1u64 << 62)))]
        volume_size: Option<u64>,
        /// 启用断点续传（默认开启）。
        #[arg(long, default_value_t = true)]
        resume: bool,
        /// 关闭断点续传。
        #[arg(long = "no-resume")]
        no_resume: bool,
        /// 启用剪贴板反馈（默认开启）。
        #[arg(long, default_value_t = true)]
        feedback: bool,
        /// 关闭剪贴板反馈。
        #[arg(long = "no-feedback")]
        no_feedback: bool,
        /// 每 N 个数据帧回报一次进度（默认 8）。
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=512))]
        report_interval: Option<u16>,
        /// 无进展超时（毫秒，默认 15000），超时上报告失败并退出。
        #[arg(long, value_parser = clap::value_parser!(u64).range(1000..=600_000))]
        timeout_ms: Option<u64>,
        /// 截屏轮询间隔（毫秒，默认 30）。
        #[arg(long, value_parser = clap::value_parser!(u64).range(5..=1000))]
        poll_interval_ms: Option<u64>,
        /// 预留：UDP 反馈监听地址（beta.1 仅剪贴板可用）。
        #[arg(long)]
        udp: Option<String>,
    },
}

/// 解析 CLI 并返回子命令枚举
pub fn parse_command() -> Command {
    Cli::parse().command
}
