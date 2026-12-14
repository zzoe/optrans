//! macOS 本地时间戳（供日志用）
//!
//! 用 `clock_gettime(CLOCK_REALTIME)` + `localtime_r` 取本地时间与毫秒。
//! 纯 libc FFI（libSystem 自动链接），不依赖外部 crate。

use std::ffi::c_int;

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

/// Darwin `struct tm`（64 位）：9 个 int 后跟 `long tm_gmtoff` 与 `char *tm_zone`
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Tm {
    tm_sec: c_int,
    tm_min: c_int,
    tm_hour: c_int,
    tm_mday: c_int,
    tm_mon: c_int,
    tm_year: c_int,
    tm_wday: c_int,
    tm_yday: c_int,
    tm_isdst: c_int,
    tm_gmtoff: i64,
    tm_zone: *const i8,
}

const CLOCK_REALTIME: c_int = 0;

unsafe extern "C" {
    fn clock_gettime(clk_id: c_int, tp: *mut Timespec) -> c_int;
    fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
}

/// 本地时间字符串：`YYYY-MM-DD HH:MM:SS.mmm`
pub fn local_timestamp() -> String {
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime 只写调用方提供的结构体
    if unsafe { clock_gettime(CLOCK_REALTIME, &mut ts) } != 0 {
        return String::from("1970-01-01 00:00:00.000");
    }
    let sec = ts.tv_sec;
    let millis = (ts.tv_nsec / 1_000_000) as i64;
    let mut tm = Tm::default();
    // SAFETY: localtime_r 是线程安全版本，写入调用方提供的 tm
    let ok = unsafe { !localtime_r(&sec, &mut tm).is_null() };
    if !ok {
        return format!("{}.{:03}", sec, millis);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        millis
    )
}
