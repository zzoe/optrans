//! Windows 剪贴板载体（CF_UNICODETEXT）
//!
//! 供 Horizon VM 内的发送端读取反馈报文、以及 Windows 本机接收端写入。
//! 手工 FFI，不依赖外部 crate。剪贴板是全局资源，读写都加 OpenClipboard
//! 重试（远端会话可能有其他程序短暂占用）。

use std::ptr;

use super::ffi::{BOOL, HANDLE, HWND, UINT};
use super::helpers::{from_wide, last_error, to_wide};
use crate::common::error::{OptransError, OptransResult};
use crate::platform::feedback_channel::FeedbackChannel;

// Win32 剪贴板常量
const CF_UNICODETEXT: UINT = 13;
const GMEM_MOVEABLE: UINT = 0x0002;

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenClipboard(hWndNewOwner: HWND) -> BOOL;
    fn CloseClipboard() -> BOOL;
    fn EmptyClipboard() -> BOOL;
    fn SetClipboardData(uFormat: UINT, h_mem: HANDLE) -> HANDLE;
    fn GetClipboardData(uFormat: UINT) -> HANDLE;
    fn IsClipboardFormatAvailable(uFormat: UINT) -> BOOL;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalAlloc(uFlags: UINT, dwBytes: usize) -> HANDLE;
    fn GlobalLock(h_mem: HANDLE) -> *mut std::ffi::c_void;
    fn GlobalUnlock(h_mem: HANDLE) -> BOOL;
}

/// Windows 剪贴板通道
#[derive(Debug, Clone, Copy, Default)]
pub struct WinClipboardChannel;

impl WinClipboardChannel {
    /// 打开剪贴板，短重试（最多 N 次，每次 10ms）
    fn open_with_retry(retries: usize) -> OptransResult<()> {
        for _ in 0..retries {
            // SAFETY: OpenClipboard(NULL=0) 以当前任务关联剪贴板
            if unsafe { OpenClipboard(0) } != 0 {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Err(OptransError::Win32(format!(
            "OpenClipboard 失败: {}",
            last_error()
        )))
    }
}

impl FeedbackChannel for WinClipboardChannel {
    fn write_text(&self, text: &str) -> OptransResult<()> {
        let wide = to_wide(text);
        let bytes = wide.len() * std::mem::size_of::<u16>();
        Self::open_with_retry(20)?;
        // 用 guard 保证任何错误路径都 CloseClipboard
        let result = (|| -> OptransResult<()> {
            // SAFETY: EmptyClipboard 必须在 OpenClipboard 成功后调用
            if unsafe { EmptyClipboard() } == 0 {
                return Err(OptransError::Win32(format!(
                    "EmptyClipboard 失败: {}",
                    last_error()
                )));
            }
            // SAFETY: GlobalAlloc 返回可移动全局内存句柄（isize，0 = 失败）
            let h_mem = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
            if h_mem == 0 {
                return Err(OptransError::Win32("GlobalAlloc 失败".into()));
            }
            // SAFETY: GlobalLock 返回可写指针，长度 = bytes，随后立即解锁
            let dst = unsafe { GlobalLock(h_mem) } as *mut u16;
            if dst.is_null() {
                return Err(OptransError::Win32("GlobalLock 失败".into()));
            }
            // SAFETY: dst 有效长度 bytes/2 = wide.len()，逐字复制
            unsafe {
                ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                GlobalUnlock(h_mem);
            }
            // SAFETY: SetClipboardData 接管 h_mem 所有权，成功后不得再释放
            let set = unsafe { SetClipboardData(CF_UNICODETEXT, h_mem) };
            if set == 0 {
                return Err(OptransError::Win32(format!(
                    "SetClipboardData 失败: {}",
                    last_error()
                )));
            }
            Ok(())
        })();
        // SAFETY: 成对调用
        unsafe { CloseClipboard() };
        result
    }

    fn read_text(&self) -> OptransResult<Option<String>> {
        // SAFETY: IsClipboardFormatAvailable 无副作用
        if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
            return Ok(None);
        }
        Self::open_with_retry(5)?;
        let result = (|| -> OptransResult<Option<String>> {
            // SAFETY: GetClipboardData 在 OpenClipboard 之后调用（isize，0 = 失败）
            let h_mem = unsafe { GetClipboardData(CF_UNICODETEXT) };
            if h_mem == 0 {
                return Ok(None);
            }
            // SAFETY: GlobalLock 返回只读指针；剪贴板文本以 null 结尾，from_wide 扫描到 null
            let src = unsafe { GlobalLock(h_mem) } as *const u16;
            if src.is_null() {
                return Ok(None);
            }
            let text = unsafe { from_wide(src) };
            // SAFETY: 解锁自己锁定的句柄（不释放，所有权归系统）
            unsafe { GlobalUnlock(h_mem) };
            Ok(Some(text))
        })();
        unsafe { CloseClipboard() };
        result
    }
}
