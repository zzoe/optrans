//! Win32 本地时间戳（供日志用）
//!
//! 用 `GetLocalTime` 直接取本地时间——不做时区换算，日志时间与用户桌面时钟一致。
//! 手工 FFI，不依赖外部 crate。

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    millisecond: u16,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLocalTime(lp_system_time: *mut SystemTime);
}

/// 本地时间字符串：`YYYY-MM-DD HH:MM:SS.mmm`
pub fn local_timestamp() -> String {
    let mut st = SystemTime::default();
    // SAFETY: GetLocalTime 只写调用方提供的栈上结构体
    unsafe { GetLocalTime(&mut st) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        st.year, st.month, st.day, st.hour, st.minute, st.second, st.millisecond
    )
}
