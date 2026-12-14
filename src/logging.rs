//! 统一日志：每行时间戳 + 规范格式 + 同时写控制台与文件（每次运行覆盖）
//!
//! 格式：`YYYY-MM-DD HH:MM:SS.mmm LEVEL target > message`
//!
//! - 时间戳取平台本地时间（Windows `GetLocalTime` / macOS `clock_gettime+localtime_r`）
//! - 文件固定为当前目录 `optrans.log`，`File::create` 截断覆盖
//! - 级别默认 Info，可用环境变量 `OPTRANS_LOG=debug|info|warn|error` 提升
//! - 每行写完即 flush：进程被 Ctrl+C/强杀时日志不丢，便于定位卡死位置

use std::fs::File;
use std::io::Write;
use std::sync::Mutex;

use log::{Level, LevelFilter, Log, Metadata, Record};

/// 日志输出文件名（每次运行覆盖）
pub const LOG_FILE: &str = "optrans.log";

struct OptransLogger {
    level: LevelFilter,
    file: Mutex<Option<File>>,
}

fn level_str(level: Level) -> &'static str {
    match level {
        Level::Error => "ERROR",
        Level::Warn => "WARN",
        Level::Info => "INFO",
        Level::Debug => "DEBUG",
        Level::Trace => "TRACE",
    }
}

impl Log for OptransLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // 去掉 crate 前缀，保留模块路径（receiver::engine > ...）
        let target = record.target().trim_start_matches("optrans::");
        let line = format!(
            "{} {:<5} {} > {}",
            crate::platform::local_timestamp(),
            level_str(record.level()),
            target,
            record.args()
        );
        // 控制台
        println!("{}", line);
        // 文件（逐行 flush：卡死/强杀时最后一行即卡点）
        if let Ok(mut guard) = self.file.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = writeln!(file, "{}", line);
                let _ = file.flush();
            }
        }
    }

    fn flush(&self) {
        if let Ok(mut guard) = self.file.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = file.flush();
            }
        }
    }
}

/// 解析 `OPTRANS_LOG` 环境变量（默认 Info）
fn level_from_env() -> LevelFilter {
    match std::env::var("OPTRANS_LOG")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "trace" => LevelFilter::Trace,
        "debug" => LevelFilter::Debug,
        "warn" => LevelFilter::Warn,
        "error" => LevelFilter::Error,
        "off" => LevelFilter::Off,
        _ => LevelFilter::Info,
    }
}

/// 初始化全局日志（覆盖 `optrans.log`）
///
/// 重复调用安全：第二次及以后直接返回，不会 panic。
pub fn init() {
    let level = level_from_env();
    // 覆盖写：每次运行从空文件开始
    let file = File::create(LOG_FILE).ok();
    let logger = OptransLogger {
        level,
        file: Mutex::new(file),
    };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(level);
        log::info!("日志级别 {:?}，日志文件: {}", level, LOG_FILE);
    }
}
