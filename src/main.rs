//! optrans 程序入口
//!
//! 解析 CLI 参数并分派到发送端或接收端逻辑（0.29）。

use log::{info, warn};
use optrans::cli::{self, Command};
use optrans::common::error::OptransResult;

fn main() -> OptransResult<()> {
    // 统一日志：时间戳 + 规范格式 + 覆盖写 optrans.log（OPTRANS_LOG=debug 可提升级别）
    optrans::logging::init();
    info!("optrans v{}", env!("CARGO_PKG_VERSION"));
    // 声明进程 DPI 感知，使截屏/尺寸返回物理像素而非逻辑像素。
    // 失败时几何换算会错位（表现为接收端永远解不出帧），必须告警。
    if !optrans::platform::set_process_dpi_aware() {
        warn!("设置 DPI 感知失败，多显示器/高 DPI 环境下几何换算可能错位");
    }
    let cmd = cli::parse_command();

    match cmd {
        Command::Send {
            path,
            module_pixels,
            gray_levels,
            frame_interval_ms,
            symbol_size,
            volume_size,
            probe,
            resume,
            no_resume,
            feedback,
            no_feedback,
            report_interval,
            timeout_ms,
            udp,
        } => {
            info!("发送模式");
            info!("  文件: {:?}", path);
            info!(
                "  参数: module_pixels={:?} gray_levels={:?} symbol_size={:?} volume_size={:?}",
                module_pixels, gray_levels, symbol_size, volume_size
            );
            info!(
                "  探测: {}，帧间隔: {:?}ms，反馈: {}",
                probe,
                frame_interval_ms,
                feedback && !no_feedback
            );
            optrans::sender::run29::run_send29(optrans::sender::run29::SendOptions {
                path,
                module_pixels,
                gray_levels,
                frame_interval_ms,
                symbol_size,
                volume_size,
                probe,
                resume: resume && !no_resume,
                feedback: feedback && !no_feedback,
                report_interval,
                timeout_ms,
                udp,
            })
        }
        Command::Receive {
            output,
            module_pixels,
            gray_levels,
            symbol_size,
            volume_size,
            resume,
            no_resume,
            feedback,
            no_feedback,
            report_interval,
            timeout_ms,
            poll_interval_ms,
            udp,
        } => {
            info!("接收模式");
            match &output {
                Some(p) => info!("  输出: {:?}", p),
                None => info!("  输出: <从发送端元数据解析>"),
            }
            info!(
                "  反馈: {}，续传: {}",
                feedback && !no_feedback,
                resume && !no_resume
            );
            optrans::receiver::run29::run_receive29(optrans::receiver::run29::ReceiveOptions {
                output,
                module_pixels,
                gray_levels,
                symbol_size,
                volume_size,
                resume: resume && !no_resume,
                feedback: feedback && !no_feedback,
                report_interval: report_interval.unwrap_or(8),
                timeout_ms: timeout_ms.unwrap_or(optrans::protocol::session::STALL_TIMEOUT_MS),
                poll_interval_ms: poll_interval_ms.unwrap_or(30),
                udp,
            })
        }
    }
}
