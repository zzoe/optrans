//! Win32 无边框全屏窗口
//!
//! 创建/销毁/绘制发送端的视觉帧显示窗口。
//! 窗口样式：WS_POPUP（无边框）、WS_EX_TOPMOST（置顶）。
//! v0.5: 真实全屏模式 —— 窗口使用完整屏幕尺寸（screen_w × screen_h）。
//! v0.6: 编码图案四周留 FRAME_MARGIN_PX 黑边，便于接收端定位。
//! modules_per_side_w / modules_per_side_h 由 (窗口尺寸 - 2×FRAME_MARGIN_PX) / module_pixels 动态计算。

use std::ffi::c_void;
use std::ptr;

use crate::common::constants::RGBA_CHANNELS;
use crate::common::error::{OptransError, OptransResult};
use crate::platform::win32::ffi;
use crate::platform::win32::helpers::{last_error, to_wide};

use log::info;

/// 窗口额外内存中存储用户数据的偏移（64 位指针 = 8 字节）
const USERDATA_OFFSET: i32 = 0;

/// `RegisterClassExW` 失败但类已存在（如重复创建窗口）时可安全忽略
const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;

/// 窗口上下文：随窗口生命周期存在的可变状态（M7+L4）。
///
/// # 指针契约
/// 通过 `Box::into_raw` 将指针存入窗口额外内存（USERDATA），
/// `wnd_proc` 在消息处理期间以 `&mut WindowContext` 访问；
/// `WM_NCDESTROY`（窗口销毁的最后一条消息）中 `Box::from_raw` 取回并释放。
/// `WM_PAINT` 之后不再有消息访问该指针，`SenderWindow::drop` 中兜底释放
/// （仅当 WM_NCDESTROY 未走到时），因此指针在整个消息流内始终有效。
struct WindowContext {
    /// 位图缓冲区（RGBA，width × height），首地址在窗口存活期间不变
    bitmap_buffer: Vec<u8>,
    /// 窗口是否已被用户关闭（WM_CLOSE / WM_DESTROY）
    closed: bool,
    /// 窗口宽度（像素）
    width: i32,
    /// 窗口高度（像素）
    height: i32,
    /// 每模块像素数（用于从 modules 反算帧像素尺寸）
    module_pixels: u32,
    /// 帧边距像素数
    frame_margin: u32,
    /// 水平方向模块数
    modules_w: u32,
    /// 垂直方向模块数
    modules_h: u32,
    /// 顶部 UI 带（进度条）高度像素。帧图案从 `frame_margin + ui_band` 行开始。
    ui_band: u32,
    /// 上一帧实际图案尺寸（像素）。0.29 允许切换 module_pixels，
    /// 尺寸变化时需要先清空帧区，避免上一模式的残留。
    last_frame_px: (usize, usize),
}

/// 从窗口 USERDATA 取回上下文指针。
///
/// # Safety
/// 调用方须处于 wnd_proc 消息处理中（指针契约见 [`WindowContext`]）。
unsafe fn ctx_ptr(hwnd: ffi::HWND) -> *mut WindowContext {
    unsafe { ffi::GetWindowLongPtrW(hwnd, USERDATA_OFFSET) as *mut WindowContext }
}

/// 发送端窗口结构
pub struct SenderWindow {
    /// 窗口句柄
    hwnd: ffi::HWND,
    /// 窗口上下文（USERDATA 同指针；Drop 时兜底释放）
    ctx: *mut WindowContext,
    /// 首个真实帧尚未绘制。`render_initial_frame` 画的白色边框只用于让用户
    /// 看到窗口已出现，必须在首个真实帧上屏时抹掉——否则它会永久留在屏上。
    first_paint: bool,
}

/// 窗口过程回调
unsafe extern "system" fn wnd_proc(
    hwnd: ffi::HWND,
    msg: ffi::UINT,
    wparam: ffi::WPARAM,
    lparam: ffi::LPARAM,
) -> ffi::LRESULT {
    match msg {
        ffi::WM_PAINT => {
            let mut ps: ffi::PAINTSTRUCT = unsafe { std::mem::zeroed() };
            let hdc = unsafe { ffi::BeginPaint(hwnd, &mut ps) };
            if hdc != ffi::NULL as ffi::HDC {
                // 获取窗口关联的上下文（通过 cbWndExtra 分配的额外窗口内存）
                let ctx = unsafe { ctx_ptr(hwnd) };
                if !ctx.is_null() {
                    let ctx = unsafe { &mut *ctx };
                    let mut rect: ffi::RECT = unsafe { std::mem::zeroed() };
                    unsafe { ffi::GetClientRect(hwnd, &mut rect) };
                    let w = rect.right - rect.left;
                    let h = rect.bottom - rect.top;

                    // 尺寸校验：客户区被系统改变（DPI 切换等）时跳过绘制，
                    // 防止 SetDIBitsToDevice 以错误 stride 读越界
                    if w > 0 && h > 0 && w == ctx.width && h == ctx.height {
                        // 只 blit 脏矩形（= 帧图案区域）：边距恒为黑，
                        // 整窗 blit 每帧要拷 2163×1260×4 ≈ 10.9MB，实测
                        // 把 200ms 节拍拖成 240ms。
                        //
                        // 源行必须由指针显式推进：自上而下 DIB 下 ySrc 与
                        // uStartScan 的语义不叠加（实测两者都传 y0 等效于从
                        // 缓冲区第 0 行取源，帧区整体下移 ui_band+margin，
                        // 顶部多出一条进度带、帧底被裁）。这里把指针移到第
                        // y0 行，ySrc/startScan 一律传 0，任何解释下都对。
                        let pr = ps.rcPaint;
                        let x0 = pr.left.max(0);
                        let y0 = pr.top.max(0);
                        let x1 = pr.right.min(w);
                        let y1 = pr.bottom.min(h);
                        if x1 > x0 && y1 > y0 {
                            let dirty_w = (x1 - x0) as ffi::DWORD;
                            let dirty_h = (y1 - y0) as ffi::DWORD;

                            // 构建 BITMAPINFO：宽度描述整幅位图（保证 stride 与
                            // 缓冲区一致），高度只描述脏区（自上而下由负号表示）
                            let bmi_header = ffi::BITMAPINFOHEADER {
                                biSize: std::mem::size_of::<ffi::BITMAPINFOHEADER>() as ffi::DWORD,
                                biWidth: w,
                                biHeight: -(dirty_h as i32),
                                biPlanes: 1,
                                biBitCount: 32,
                                biCompression: ffi::BI_RGB,
                                ..Default::default()
                            };

                            let bmi = ffi::BITMAPINFO {
                                bmiHeader: bmi_header,
                                bmiColors: [ffi::RGBQUAD {
                                    rgbBlue: 0,
                                    rgbGreen: 0,
                                    rgbRed: 0,
                                    rgbReserved: 0,
                                }],
                            };

                            // 源指针推进到脏区首行（列偏移仍交给 xSrc）
                            let stride = (w as usize) * RGBA_CHANNELS;
                            let src = unsafe {
                                (ctx.bitmap_buffer.as_ptr() as *const u8).add(y0 as usize * stride)
                            } as *const c_void;

                            unsafe {
                                ffi::SetDIBitsToDevice(
                                    hdc,
                                    x0,
                                    y0,
                                    dirty_w,
                                    dirty_h,
                                    x0,
                                    0,
                                    0,
                                    dirty_h as ffi::UINT,
                                    src,
                                    &bmi,
                                    ffi::DIB_RGB_COLORS,
                                );
                            }
                        }
                    }
                }
                unsafe { ffi::EndPaint(hwnd, &ps) };
            }
            0
        }
        ffi::WM_ERASEBKGND => {
            // 防止闪烁：返回非零表示已处理
            1
        }
        ffi::WM_SETCURSOR => {
            // 隐藏全屏窗口上的光标，防止干扰接收端截图
            1
        }
        ffi::WM_WINDOWPOSCHANGING => {
            // 强制保持 TOPMOST，防止被其他窗口覆盖（如系统对话框）
            let pos = lparam as *mut ffi::WINDOWPOS;
            if !pos.is_null() {
                unsafe {
                    (*pos).flags &= !(ffi::SWP_NOZORDER);
                    (*pos).flags |= ffi::SWP_NOMOVE | ffi::SWP_NOSIZE;
                    (*pos).hwndInsertAfter = ffi::HWND_TOPMOST;
                }
            }
            0
        }
        ffi::WM_DESTROY | ffi::WM_CLOSE => {
            let ctx = unsafe { ctx_ptr(hwnd) };
            if !ctx.is_null() {
                unsafe { (*ctx).closed = true };
            }
            unsafe { ffi::PostQuitMessage(0) };
            0
        }
        ffi::WM_NCDESTROY => {
            // 窗口销毁的最后一条消息：取回并释放上下文（指针契约见 WindowContext）
            let ctx = unsafe { ctx_ptr(hwnd) };
            if !ctx.is_null() {
                unsafe {
                    let _ = Box::from_raw(ctx);
                    ffi::SetWindowLongPtrW(hwnd, USERDATA_OFFSET, 0);
                }
            }
            unsafe { ffi::DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { ffi::DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

impl SenderWindow {
    /// 创建无边框真实全屏窗口（screen_w × screen_h）
    ///
    /// # 参数
    /// - `module_pixels`: 每模块像素数
    /// - `frame_margin`: 帧边距像素数
    pub fn create(module_pixels: u32, frame_margin: u32) -> OptransResult<Self> {
        let screen_w = unsafe { ffi::GetSystemMetrics(ffi::SM_CXSCREEN) };
        let screen_h = unsafe { ffi::GetSystemMetrics(ffi::SM_CYSCREEN) };
        if screen_w <= 0 || screen_h <= 0 {
            return Err(OptransError::WindowCreation(format!(
                "GetSystemMetrics 返回非法屏幕尺寸: {}x{}",
                screen_w, screen_h
            )));
        }
        // L3: saturating_sub 防止边距大于屏幕时下溢
        let modules_w = (screen_w as u32).saturating_sub(frame_margin * 2) / module_pixels;
        let modules_h = (screen_h as u32).saturating_sub(frame_margin * 2) / module_pixels;
        Self::create_sized(module_pixels, modules_w, modules_h, frame_margin)
    }

    /// 创建指定模块尺寸的居中窗口（动态帧尺寸）
    pub fn create_sized(
        module_pixels: u32,
        modules_w: u32,
        modules_h: u32,
        frame_margin: u32,
    ) -> OptransResult<Self> {
        if modules_w == 0 || modules_h == 0 {
            return Err(OptransError::WindowCreation(format!(
                "模块尺寸为 0: modules={}x{} (module_pixels={})",
                modules_w, modules_h, module_pixels
            )));
        }
        // 顶部进度带高度：进度条画在窗口最上方，其下仍留整段 frame_margin 静默区
        let ui_band = crate::common::constants::UI_BAND_PX;

        let hinstance = unsafe { ffi::GetModuleHandleW(ptr::null()) };
        if hinstance == ffi::NULL as ffi::HINSTANCE {
            return Err(OptransError::WindowCreation(format!(
                "GetModuleHandleW 失败: {}",
                last_error()
            )));
        }

        let class_name = to_wide("OptransSenderWindow");
        let window_title = to_wide("optrans - Optical Transfer");

        // 窗口尺寸 = 帧图案尺寸 + 2×frame_margin 边距 + 顶部 UI 带
        // L3: saturating 链防止超大参数溢出为负
        let window_w = (modules_w as usize)
            .saturating_mul(module_pixels as usize)
            .saturating_add(frame_margin as usize * 2)
            .min(i32::MAX as usize) as i32;
        let window_h = (modules_h as usize)
            .saturating_mul(module_pixels as usize)
            .saturating_add(frame_margin as usize * 2)
            .saturating_add(ui_band as usize)
            .min(i32::MAX as usize) as i32;

        // 居中显示
        let screen_w = unsafe { ffi::GetSystemMetrics(ffi::SM_CXSCREEN) };
        let screen_h = unsafe { ffi::GetSystemMetrics(ffi::SM_CYSCREEN) };
        if screen_w <= 0 || screen_h <= 0 {
            return Err(OptransError::WindowCreation(format!(
                "GetSystemMetrics 返回非法屏幕尺寸: {}x{}",
                screen_w, screen_h
            )));
        }
        let win_x = ((screen_w - window_w) / 2).max(0);
        let win_y = ((screen_h - window_h) / 2).max(0);

        // 帧图案实际像素尺寸（= modules × module_pixels，≤ 窗口尺寸 - 2×frame_margin）
        let adjusted_w = (modules_w * module_pixels) as i32;
        let adjusted_h = (modules_h * module_pixels) as i32;

        // 注册窗口类 —— 显式初始化所有字段
        let wc = ffi::WNDCLASSEXW {
            cbSize: std::mem::size_of::<ffi::WNDCLASSEXW>() as ffi::UINT,
            style: ffi::CS_HREDRAW | ffi::CS_VREDRAW | ffi::CS_OWNDC,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: std::mem::size_of::<isize>() as i32, // 为 SetWindowLongPtrW 分配指针空间
            hInstance: hinstance,
            hIcon: ffi::NULL as ffi::HICON,
            hCursor: ffi::NULL as ffi::HCURSOR,
            hbrBackground: ffi::NULL as ffi::HBRUSH, // 我们自己处理背景
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: ffi::NULL as ffi::HICON,
        };

        let atom = unsafe { ffi::RegisterClassExW(&wc) };
        if atom == 0 {
            // M7: 类已注册（如重复创建窗口）可安全复用，无需报错
            let err = unsafe { ffi::GetLastError() };
            if err != ERROR_CLASS_ALREADY_EXISTS {
                return Err(OptransError::WindowCreation(format!(
                    "RegisterClassExW 失败: {}",
                    last_error()
                )));
            }
        }

        // 创建窗口（居中显示，尺寸 = window_w × window_h）
        let hwnd = unsafe {
            ffi::CreateWindowExW(
                ffi::WS_EX_TOPMOST,
                class_name.as_ptr(),
                window_title.as_ptr(),
                ffi::WS_POPUP | ffi::WS_VISIBLE,
                win_x, // 居中 X
                win_y, // 居中 Y
                window_w,
                window_h,
                ffi::NULL as ffi::HWND,
                ffi::NULL,
                hinstance,
                ptr::null(),
            )
        };

        if hwnd == ffi::NULL as ffi::HWND {
            return Err(OptransError::WindowCreation(format!(
                "CreateWindowExW 失败: {}",
                last_error()
            )));
        }

        // 分配窗口上下文（位图缓冲区初始化为全黑），Box::into_raw 存入 USERDATA
        let ctx = Box::into_raw(Box::new(WindowContext {
            bitmap_buffer: vec![0u8; (window_w as usize) * (window_h as usize) * RGBA_CHANNELS],
            closed: false,
            width: window_w,
            height: window_h,
            module_pixels,
            frame_margin,
            modules_w,
            modules_h,
            ui_band,
            last_frame_px: (0, 0),
        }));
        unsafe {
            ffi::SetWindowLongPtrW(hwnd, USERDATA_OFFSET, ctx as isize);
        }

        let mut window = SenderWindow {
            hwnd,
            ctx,
            first_paint: true,
        };

        // 渲染醒目的初始帧：全黑底色 + 白色窗口边缘边框
        window.render_initial_frame();

        // 强制显示并置顶
        window.show();

        // 隐藏系统光标，防止叠加在编码图案上干扰接收端截图
        unsafe { ffi::ShowCursor(ffi::FALSE) };

        // 通知用户窗口位置和帧尺寸
        info!(
            "全屏窗口已显示 (0,0) {}×{}，帧图案 {}×{}（{}px边距），modules=({}w×{}h), module_pixels={}",
            window_w,
            window_h,
            adjusted_w,
            adjusted_h,
            frame_margin,
            modules_w,
            modules_h,
            module_pixels
        );

        Ok(window)
    }

    /// 渲染初始帧（全黑）。窗口可见性由顶部进度带提供。
    fn render_initial_frame(&mut self) {
        // SAFETY: ctx 由 create_sized 分配且有效，未销毁前不释放
        let ctx = unsafe { &mut *self.ctx };

        // 全黑。窗口可见性由顶部进度带提供（首帧之前先画一次空进度条），
        // 不再画白色边框——那条白边会永久留在屏上，并在帧四周制造额外黑白
        // 游程，污染接收端的 finder 候选与模块尺寸估计。
        ctx.bitmap_buffer.fill(0);

        // 缓冲区首地址存入窗口额外内存（wnd_proc 通过 USERDATA 取回）
        unsafe {
            ffi::SetWindowLongPtrW(self.hwnd, USERDATA_OFFSET, self.ctx as isize);
        }
    }

    /// 更新位图缓冲区并触发重绘
    ///
    /// 帧像素（adjusted_w × adjusted_h）居中写入 bitmap_buffer，四周留黑边。
    /// `pixels` 是 adjusted_w × adjusted_h 的 RGBA 像素数据。
    pub fn update_bitmap(&mut self, pixels: &[u8]) {
        // SAFETY: ctx 由 create_sized 分配且有效，未销毁前不释放
        let ctx = unsafe { &*self.ctx };
        let frame_w = ctx.modules_w * ctx.module_pixels;
        let frame_h = ctx.modules_h * ctx.module_pixels;
        self.update_frame(pixels, frame_w, frame_h);
    }

    /// 按显式图案尺寸更新（0.29 参数切换用）
    ///
    /// 窗口创建时按引导参数（4px）确定帧区大小；数据阶段可能切到 2/3px，
    /// 图案像素尺寸随之变化。尺寸变化时先清空帧区，避免上一模式残留污染
    /// finder 扫描。
    pub fn update_frame(&mut self, pixels: &[u8], frame_w: u32, frame_h: u32) {
        // SAFETY: ctx 由 create_sized 分配且有效，未销毁前不释放
        let ctx = unsafe { &mut *self.ctx };
        let window_w = ctx.width as usize;
        let area_w = (ctx.modules_w * ctx.module_pixels) as usize;
        let area_h = (ctx.modules_h * ctx.module_pixels) as usize;
        let margin = ctx.frame_margin as usize;
        let frame_top = margin + ctx.ui_band as usize;

        // 首个真实帧：整窗清零，清掉 UI 带之外可能残留的内容。
        // 之后不再每帧 fill(0)：边距恒为黑，整窗填充是每帧 10.9MB 的无谓 memset。
        if self.first_paint {
            ctx.bitmap_buffer.fill(0);
        }

        let fw = (frame_w as usize).min(area_w);
        let fh = (frame_h as usize).min(area_h);
        let src_stride = fw * RGBA_CHANNELS;
        let dst_stride = window_w * RGBA_CHANNELS;
        let dst_base = frame_top * dst_stride + margin * RGBA_CHANNELS;

        // 尺寸变化：清空整块帧区（只发生在阶段切换时）
        if (fw, fh) != ctx.last_frame_px {
            for row in 0..area_h {
                let start = dst_base + row * dst_stride;
                ctx.bitmap_buffer[start..start + area_w * RGBA_CHANNELS].fill(0);
            }
            ctx.last_frame_px = (fw, fh);
        }

        let expected_len = fw * fh * RGBA_CHANNELS;
        let copy_len = pixels.len().min(expected_len);
        let rows = copy_len.div_ceil(src_stride.max(1));
        for row in 0..rows {
            let row_start = row * src_stride;
            let row_end = (row_start + src_stride).min(copy_len);
            let row_data = &pixels[row_start..row_end];
            let dst_start = dst_base + row * dst_stride;
            let dst_end = dst_start + row_data.len();
            ctx.bitmap_buffer[dst_start..dst_end].copy_from_slice(row_data);
        }

        // 触发 WM_PAINT
        if self.first_paint {
            self.first_paint = false;
            // 首帧整窗重绘：把「黑边距 + 帧」一次性刷上屏，此后只刷帧区域
            self.invalidate_full();
        } else {
            self.invalidate();
        }
    }

    /// 更新顶部进度带并立即重绘该带（不 flush，留给随后的 `update_bitmap`）
    ///
    /// 进度带与帧区域分开失效：两次 `UpdateWindow` 各自带一个矩形 `rcPaint`，
    /// 若同时失效两块，update region 的包围盒会退化成整窗，脏矩形优化失效。
    pub fn update_progress(&mut self, view: &crate::sender::progress::ProgressView) {
        // SAFETY: ctx 由 create_sized 分配且有效，未销毁前不释放
        let ctx = unsafe { &mut *self.ctx };
        let win_w = ctx.width as usize;
        let band_h = ctx.ui_band as usize;
        if win_w == 0 || band_h == 0 {
            return;
        }
        let band_len = win_w * band_h * RGBA_CHANNELS;
        if ctx.bitmap_buffer.len() >= band_len {
            crate::sender::progress::draw(&mut ctx.bitmap_buffer[..band_len], win_w, band_h, view);
        }
        let band_rect = ffi::RECT {
            left: 0,
            top: 0,
            right: win_w as i32,
            bottom: band_h as i32,
        };
        unsafe {
            ffi::InvalidateRect(self.hwnd, &band_rect, 0);
            ffi::UpdateWindow(self.hwnd);
        }
    }

    /// 显示窗口并强制置顶
    pub fn show(&mut self) {
        unsafe {
            ffi::ShowWindow(self.hwnd, ffi::SW_SHOW);
            // 强制置顶：确保窗口在所有其他窗口之上（修复远程桌面等场景中被覆盖的问题）
            ffi::SetWindowPos(
                self.hwnd,
                ffi::HWND_TOPMOST,
                0,
                0,
                0,
                0,
                ffi::SWP_NOMOVE | ffi::SWP_NOSIZE | ffi::SWP_SHOWWINDOW,
            );
            ffi::UpdateWindow(self.hwnd);
            // 首次整窗绘制：位图缓冲创建时全零 → 整屏黑底（含边距）。
            // 之后 update_bitmap 只失效帧区域，边距不会被再绘制，必须在这里刷黑。
            // SAFETY: hwnd 有效；lpRect=NULL 表示整个客户区
            ffi::InvalidateRect(self.hwnd, ptr::null(), 0);
            ffi::UpdateWindow(self.hwnd);
        }
    }

    /// 使窗口客户区的「帧图案区域」无效，触发重绘，并等待像素上屏。
    ///
    /// 只失效帧区域而非整窗：边距在会话内恒为黑（缓冲区创建时清零、永不写），
    /// 整窗失效会让 WM_PAINT 每帧 blit 约 10.9MB，实测把 200ms 节拍拖到 240ms。
    ///
    /// 三步保证帧已展示：
    /// 1. `InvalidateRect` + `UpdateWindow` — 同步发送 WM_PAINT，SetDIBitsToDevice 执行
    /// 2. `GdiFlush` — 刷新 GDI 命令缓冲区，确保绘制命令已提交到显示驱动
    /// 3. `DwmFlush` — 阻塞等待 DWM 完成下一次合成，确保像素已从 framebuffer
    ///    提交到屏幕。远程桌面场景下，这保证远程桌面协议捕获到的是最新帧
    ///    而非上一帧（DWM 未合成时捕获会拿到旧内容）。
    fn invalidate(&self) {
        // SAFETY: ctx 由 create_sized 分配且有效，未销毁前不释放
        let ctx = unsafe { &*self.ctx };
        let frame_w = (ctx.modules_w * ctx.module_pixels) as i32;
        let frame_h = (ctx.modules_h * ctx.module_pixels) as i32;
        let margin = ctx.frame_margin as i32;
        let top = margin + ctx.ui_band as i32;
        let frame_rect = ffi::RECT {
            left: margin,
            top,
            right: margin + frame_w,
            bottom: top + frame_h,
        };
        unsafe {
            // 只标记帧区域为"脏"（bErase=0，不擦背景）
            ffi::InvalidateRect(self.hwnd, &frame_rect, 0);
            // 立即发送 WM_PAINT（跳过消息队列）
            ffi::UpdateWindow(self.hwnd);
            // 强制 GDI 立即执行所有排队的绘制命令
            ffi::GdiFlush();
            // 等待 DWM 完成合成，确保像素已上屏
            // DWM 按 vsync 刷新（~60Hz），此调用阻塞至下一次合成完成
            let _ = ffi::DwmFlush();
        }
    }

    /// 使整个客户区无效并重绘（仅首帧使用：把黑边距与帧一次性刷上屏）。
    fn invalidate_full(&self) {
        unsafe {
            // SAFETY: hwnd 有效；lpRect=NULL 表示整个客户区
            ffi::InvalidateRect(self.hwnd, ptr::null(), 0);
            ffi::UpdateWindow(self.hwnd);
            ffi::GdiFlush();
            let _ = ffi::DwmFlush();
        }
    }

    /// 处理 Windows 消息
    ///
    /// 返回 `true` 如果应该继续运行，`false` 如果收到了退出消息。
    pub fn process_messages(&self) -> bool {
        let mut msg: ffi::MSG = unsafe { std::mem::zeroed() };

        while unsafe { ffi::PeekMessageW(&mut msg, ffi::NULL as ffi::HWND, 0, 0, ffi::PM_REMOVE) }
            != 0
        {
            if msg.message == ffi::WM_QUIT {
                return false;
            }
            unsafe {
                ffi::TranslateMessage(&msg);
                ffi::DispatchMessageW(&msg);
            }
        }

        // 检查窗口是否已关闭（M7+L4: 读窗口上下文而非全局标志）
        // SAFETY: ctx 由 create_sized 分配且有效，未销毁前不释放
        let closed = unsafe { (*self.ctx).closed };
        if closed {
            return false;
        }

        true
    }

    /// 在超时时间内处理消息并等待
    ///
    /// 使用 `MsgWaitForMultipleObjects` 阻塞等待，线程在无消息时真正挂起，零 CPU 占用。
    /// 消息到达时立即唤醒处理，确保 UI 响应性。
    ///
    /// **绝对超时**：以 `Instant` 记录截止时刻，每轮只等剩余时间。相对超时（每轮
    /// 都等满 `ms`）在持续有输入消息的环境里永不返回——远程桌面持续投递
    /// 鼠标/绘制/输入消息，实测导致发送端在 EOT 驻留阶段卡死。
    ///
    /// 返回 `true` 如果应该继续运行，`false` 如果收到了退出消息。
    pub fn wait_with_message_pump(&self, ms: u64) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        loop {
            if !self.process_messages() {
                return false;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = (deadline - now).as_millis().max(1) as u32;
            // 立即返回也有意义：醒来后回到循环顶部处理消息并重算剩余时间
            let _ = unsafe {
                ffi::MsgWaitForMultipleObjects(0, std::ptr::null(), 0, remaining, ffi::QS_ALLINPUT)
            };
        }
        true
    }
}

impl Drop for SenderWindow {
    fn drop(&mut self) {
        // 恢复系统光标
        unsafe { ffi::ShowCursor(ffi::TRUE) };
        if self.hwnd != ffi::NULL as ffi::HWND {
            unsafe {
                // DestroyWindow 触发 WM_NCDESTROY，wnd_proc 中已释放上下文并将
                // USERDATA 清零；仅当 DestroyWindow 未能送达消息（窗口已由系统
                // 销毁）时 USERDATA 仍非零，此时兜底释放。
                ffi::DestroyWindow(self.hwnd);
                let ctx = ffi::GetWindowLongPtrW(self.hwnd, USERDATA_OFFSET) as *mut WindowContext;
                if !ctx.is_null() {
                    drop(Box::from_raw(ctx));
                }
            }
            self.hwnd = ffi::NULL as ffi::HWND;
            self.ctx = ptr::null_mut();
        }
    }
}
