//! 0.29 帧渲染：几何计算 + 控制/数据帧
//!
//! 所有帧共用同一块「帧图案区」，只切换 `module_pixels`：
//! - 控制帧固定 4px / 8 级（引导参数）；
//! - 数据帧按提交参数渲染，模块数 = 帧区像素 / module_pixels。
//!
//! 这样发送端无需为参数切换重建窗口，接收端也只需要按 finder 定位。

use crate::common::constants::{
    FRAME_MARGIN_PX_DEFAULT, GRAY_LEVELS_DEFAULT, RGBA_CHANNELS, UI_BAND_PX,
};
use crate::common::error::{OptransError, OptransResult};
use crate::common::types::GrayEncodingConfig;
use crate::encoder::render::{render_frame_default, render_frame_repeated};
use crate::protocol::frame::{ControlFrame, build_control, build_data};
use crate::protocol::probe::Params;
use crate::protocol::{GUIDE_MODULE_PIXELS, MAX_CONTROL_BYTES};

/// 帧图案几何
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// 帧图案区的像素尺寸（窗口内可用区域）
    pub area_px: (u32, u32),
    pub module_pixels: u32,
    pub modules_w: u32,
    pub modules_h: u32,
}

impl Geometry {
    /// 帧图案的实际像素尺寸（≤ area_px）
    pub fn frame_px(&self) -> (u32, u32) {
        (
            self.modules_w * self.module_pixels,
            self.modules_h * self.module_pixels,
        )
    }

    /// 数据模块总数
    pub fn data_modules(&self) -> usize {
        let total = self.modules_w as usize * self.modules_h as usize;
        let finder = 3 * 7 * 7;
        let format = 2 * self.modules_w.saturating_sub(14) as usize;
        total.saturating_sub(finder).saturating_sub(format)
    }

    /// 数据区可承载的原始字节数
    pub fn payload_capacity(&self, gray_levels: u32) -> usize {
        let bits = GrayEncodingConfig::new(gray_levels)
            .map(|c| c.bits_per_module() as usize)
            .unwrap_or(3);
        self.data_modules() * bits / 8
    }
}

/// 依据帧图案区尺寸与模块像素数计算几何
pub fn geometry(area_px: (u32, u32), module_pixels: u32) -> OptransResult<Geometry> {
    if module_pixels < 2 || module_pixels > 16 {
        return Err(OptransError::InvalidArgument(format!(
            "module_pixels 超出范围 2..16: {}",
            module_pixels
        )));
    }
    let modules_w = area_px.0 / module_pixels;
    let modules_h = area_px.1 / module_pixels;
    if modules_w < 14 || modules_h < 14 {
        return Err(OptransError::InvalidArgument(format!(
            "帧图案区过小: {}x{} px @ {}px",
            area_px.0, area_px.1, module_pixels
        )));
    }
    Ok(Geometry {
        area_px,
        module_pixels,
        modules_w,
        modules_h,
    })
}

/// 引导几何（控制帧固定 4px）
pub fn guide_geometry(area_px: (u32, u32)) -> OptransResult<Geometry> {
    geometry(area_px, GUIDE_MODULE_PIXELS)
}

/// 由屏幕尺寸推帧图案区（扣除边距与顶部进度带）
pub fn area_for_screen(screen: (i32, i32)) -> (u32, u32) {
    let margin = FRAME_MARGIN_PX_DEFAULT as i32;
    let ui = UI_BAND_PX as i32;
    let w = (screen.0 - 2 * margin).max(0) as u32;
    let h = (screen.1 - 2 * margin - ui).max(0) as u32;
    (w, h)
}

/// 渲染控制帧（引导参数）
pub fn render_control(
    control: &ControlFrame,
    seq: u16,
    area_px: (u32, u32),
) -> OptransResult<Vec<u8>> {
    let geo = guide_geometry(area_px)?;
    let payload_len = control.encode().len();
    if payload_len > MAX_CONTROL_BYTES {
        return Err(OptransError::InvalidArgument("控制帧过长".to_string()));
    }
    let capacity = geo.payload_capacity(GRAY_LEVELS_DEFAULT);
    if payload_len > capacity {
        return Err(OptransError::InvalidArgument(format!(
            "控制帧超出帧容量: {} > {}",
            payload_len, capacity
        )));
    }
    let frame = build_control(control, seq)?;
    let cfg = GrayEncodingConfig::new(GRAY_LEVELS_DEFAULT)?;
    // 控制帧载荷很短，把单份数据模块序列在数据区循环铺满：
    // 中间区域全部利用（不再大片留白），并形成空间冗余供接收端多份校验。
    Ok(render_frame_repeated(
        &frame,
        geo.module_pixels,
        geo.modules_w,
        geo.modules_h,
        &cfg,
    ))
}

/// 渲染数据帧（按提交/探测参数）
pub fn render_data(
    payload: &[u8],
    seq: u16,
    area_px: (u32, u32),
    params: &Params,
) -> OptransResult<Vec<u8>> {
    if !params.is_valid() {
        return Err(OptransError::InvalidArgument(format!(
            "数据参数非法: {:?}",
            params
        )));
    }
    let geo = geometry(area_px, params.module_pixels as u32)?;
    let capacity = geo.payload_capacity(params.gray_levels as u32);
    let encoded_len = crate::common::reed_solomon_utils::rs_encoded_size(payload.len());
    if encoded_len > capacity {
        return Err(OptransError::InvalidArgument(format!(
            "数据载荷经 RS 编码后超出帧容量: {}（原始 {}） > {}",
            encoded_len,
            payload.len(),
            capacity
        )));
    }
    let frame = build_data(payload.to_vec(), seq)?;
    let cfg = GrayEncodingConfig::new(params.gray_levels as u32)?;
    Ok(render_frame_default(
        &frame,
        geo.module_pixels,
        geo.modules_w,
        geo.modules_h,
        &cfg,
        false,
    ))
}

/// 帧像素缓冲区占用（供窗口尺寸检查）
pub fn frame_buffer_len(geo: &Geometry) -> usize {
    let (w, h) = geo.frame_px();
    w as usize * h as usize * RGBA_CHANNELS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::frame::Phase;

    #[test]
    fn geometry_capacity_reasonable() {
        let geo = geometry((1880, 1034), 4).unwrap();
        assert_eq!(geo.modules_w, 470);
        assert_eq!(geo.modules_h, 258);
        let cap8 = geo.payload_capacity(8);
        assert!(cap8 > 40_000 && cap8 < 50_000);
        // 16 级比 8 级多 1/3 左右
        assert!(geo.payload_capacity(16) > cap8);
    }

    #[test]
    fn render_control_and_data_sizes() {
        let area = (800, 600);
        let cf = ControlFrame::new(Phase::PassEnd, vec![]);
        let pixels = render_control(&cf, 1, area).unwrap();
        let geo = guide_geometry(area).unwrap();
        assert_eq!(
            pixels.len(),
            geo.frame_px().0 as usize * geo.frame_px().1 as usize * 4
        );

        let data = vec![7u8; 100];
        let px = render_data(&data, 2, area, &Params::new(3, 8)).unwrap();
        let geo3 = geometry(area, 3).unwrap();
        assert_eq!(
            px.len(),
            geo3.frame_px().0 as usize * geo3.frame_px().1 as usize * 4
        );
    }

    #[test]
    fn rejects_payload_over_capacity() {
        let area = (200, 200);
        let data = vec![0u8; 100_000];
        assert!(render_data(&data, 0, area, &Params::new(4, 8)).is_err());
    }
}
