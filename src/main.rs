//! optrans 程序入口
//!
//! 解析 CLI 参数并分派到发送端或接收端逻辑。

use log::{info, warn};
use optrans::cli::{self, Command};
use optrans::common::constants;
use optrans::common::error::OptransResult;
use optrans::common::types::validate_module_pixels;

fn main() -> OptransResult<()> {
    // 统一日志：时间戳 + 规范格式 + 覆盖写 optrans.log（OPTRANS_LOG=debug 可提升级别）
    optrans::logging::init();
    // 声明进程 DPI 感知，使截屏/尺寸返回物理像素而非逻辑像素。
    // 失败时几何换算会错位（表现为接收端永远解不出帧），必须告警。
    if !optrans::platform::set_process_dpi_aware() {
        warn!("设置 DPI 感知失败，多显示器/高 DPI 环境下几何换算可能错位");
    }
    let cmd = cli::parse_command();

    match cmd {
        Command::Send { path, gray_levels, module_pixels, frame_interval_ms, feedback, no_feedback, fec_parity, feedback_timeout_ms } => {
            validate_module_pixels(module_pixels)?;
            // 反馈默认开启；--no-feedback 显式关闭
            let feedback = feedback && !no_feedback;
            let fec = optrans::common::fec::FecParams::default();
            info!("发送模式");
            info!("  文件: {:?}", path);
            info!("  模块像素: {}", module_pixels);
            info!("  帧间隔: {}ms", frame_interval_ms);
            info!("  帧边距: {}px", constants::FRAME_MARGIN_PX_DEFAULT);
            info!("  灰度级数: {}", gray_levels);
            info!("  心跳: 启用");
            info!("  FEC 参数: k={} m={}", fec.k, fec.m);
            info!("  反馈: {}", if feedback { "开启（等待接收端确认后发送）" } else { "关闭" });
            // 每组 parity 数：显式指定优先；否则反馈模式 16，盲发模式全量 m
            let parity = fec_parity
                .unwrap_or(if feedback { 16 } else { fec.m as u16 })
                .max(1)
                .min(fec.m as u16);
            info!("  每组校验分片: {}", parity);
            if feedback {
                let cfg = optrans::platform::feedback_channel::FeedbackConfig {
                    report_interval_frames: 8,
                    wait_timeout_ms: feedback_timeout_ms,
                };
                optrans::sender::transmit::run_send(
                    path,
                    gray_levels,
                    module_pixels,
                    frame_interval_ms,
                    Some(cfg),
                    parity,
                )
            } else {
                optrans::sender::transmit::run_send(
                    path,
                    gray_levels,
                    module_pixels,
                    frame_interval_ms,
                    None,
                    parity,
                )
            }
        }
        Command::Receive { output, feedback, no_feedback, feedback_interval, feedback_timeout_ms } => {
            validate_module_pixels(constants::MODULE_PIXELS_DEFAULT)?;
            let feedback = feedback && !no_feedback;
            info!("接收模式");
            match &output {
                Some(p) => info!("  输出: {:?}", p),
                None => info!("  输出: <从发送端元数据解析>"),
            }
            info!("  模块像素: {}", constants::MODULE_PIXELS_DEFAULT);
            info!("  反馈: {}", if feedback { "开启" } else { "关闭" });
            let fb = if feedback {
                Some(optrans::platform::feedback_channel::FeedbackConfig {
                    report_interval_frames: feedback_interval,
                    wait_timeout_ms: feedback_timeout_ms,
                })
            } else {
                None
            };
            optrans::receiver::engine::run_receive(output, fb)
        }
    }
}
