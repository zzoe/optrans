//! 0.29 帧解码（免 RS）
//!
//! 格式信息仍然带 CRC，用来校正 `modules_w`；`modules_h` 没有可校验信息，
//! 用报文 CRC（控制帧）或 tile CRC 成功率作为裁决，失败时做小范围扫描。

use crate::common::error::{OptransError, OptransResult};
use crate::common::mask;
use crate::common::types::{EncodingMode, FrameLocation, FrameType, GrayEncodingConfig};
use crate::decoder::decode as base;
use crate::decoder::extract;
use crate::protocol::frame::{ControlFrame, TILE_HEADER_LEN, Tile};
use crate::protocol::{GUIDE_GRAY_LEVELS, MAX_CONTROL_BYTES};

/// 解码后的原始载荷 + 灰度直方图（8 个 32 级区间，计数饱和到 255）
pub struct RawFrame {
    pub payload: Vec<u8>,
    pub gray_hist: [u8; 8],
}

fn histogram(values: &[u8]) -> [u8; 8] {
    let mut hist = [0u8; 8];
    for &v in values {
        let bin = (v as usize / 32).min(7);
        hist[bin] = hist[bin].saturating_add(1);
    }
    hist
}

/// 解码一帧原始载荷（不做 RS），并统计数据模块亮度直方图
pub fn decode_payload_raw(
    pixels: &[u8],
    img_width: i32,
    img_height: i32,
    loc: &FrameLocation,
    payload_bytes: usize,
    gray_levels: u32,
) -> OptransResult<RawFrame> {
    if payload_bytes == 0 {
        return Ok(RawFrame {
            payload: Vec::new(),
            gray_hist: [0u8; 8],
        });
    }
    let config = GrayEncodingConfig::new(gray_levels)?;
    let bits = config.bits_per_module() as usize;
    let modules_needed = (payload_bytes * 8).div_ceil(bits);
    let mode = EncodingMode::Gray(gray_levels);
    let values =
        extract::extract_data_modules(pixels, img_width, img_height, loc, modules_needed, &mode);
    if values.len() < modules_needed {
        return Err(OptransError::FrameDecode(format!(
            "数据模块不足: 需要 {}，实际 {}",
            modules_needed,
            values.len()
        )));
    }
    let relevant = &values[..modules_needed];
    let thresholds = fitted_thresholds(relevant, gray_levels, &config.thresholds);
    let decoded = extract::decode_gray_n(relevant, gray_levels, &thresholds, payload_bytes);
    Ok(RawFrame {
        payload: mask::apply_mask(&decoded),
        gray_hist: histogram(relevant),
    })
}

/// 0.29 阈值标定：把实测电平聚类后拟合线性映射
///
/// 旧路径的 k-means 在控制帧这种小样本（几十个模块）下会把相邻电平合并；
/// 而按分位数直接缩放又会在最高电平样本稀少时把整条轴压偏。这里先把
/// 采样值按间隙聚成若干电平簇，再把簇心回归到「理想等距电平」上，
/// 缺失的电平由回归线补出，阈值取相邻电平中点。
fn fitted_thresholds(values: &[u8], levels: u32, ideal: &[u8]) -> Vec<u8> {
    let lv = levels as usize;
    if lv < 2 || values.is_empty() {
        return ideal.to_vec();
    }
    let mut counts = [0u32; 256];
    for &v in values {
        counts[v as usize] += 1;
    }
    // 按间隙聚类（间隙阈值随电平密度调整）
    let max_gap = ((255.0 / (lv - 1) as f64) * 0.35).max(3.0);
    let mut clusters: Vec<(f64, f64)> = Vec::new(); // (加权和, 权重)
    let mut prev: Option<usize> = None;
    for v in 0..256usize {
        let n = counts[v];
        if n == 0 {
            continue;
        }
        if prev.map(|p| (v - p) as f64 > max_gap).unwrap_or(true) {
            clusters.push((0.0, 0.0));
        }
        let c = clusters.last_mut().unwrap();
        c.0 += v as f64 * n as f64;
        c.1 += n as f64;
        prev = Some(v);
    }

    // 簇心 → 最近电平序号，并用加权最小二乘拟合 (序号, 电平值)
    let mut used = vec![false; lv];
    let mut sum_x = 0.0;
    let mut sum_y = 0.0;
    let mut sum_xx = 0.0;
    let mut sum_xy = 0.0;
    let mut n = 0.0;
    for &(weighted_sum, weight) in &clusters {
        if weight <= 0.0 {
            continue;
        }
        let mean = weighted_sum / weight;
        let idx =
            ((mean / 255.0 * (lv - 1) as f64).round() as i32).clamp(0, lv as i32 - 1) as usize;
        if used[idx] {
            continue;
        }
        used[idx] = true;
        let x = idx as f64;
        sum_x += x * weight;
        sum_y += mean * weight;
        sum_xx += x * x * weight;
        sum_xy += x * mean * weight;
        n += weight;
    }
    if n < 2.0 {
        return ideal.to_vec();
    }
    let mean_x = sum_x / n;
    let mean_y = sum_y / n;
    let var = sum_xx / n - mean_x * mean_x;
    if var <= f64::EPSILON {
        return ideal.to_vec();
    }
    let slope = (sum_xy / n - mean_x * mean_y) / var;
    let intercept = mean_y - slope * mean_x;
    if !slope.is_finite() || !intercept.is_finite() || slope <= 1.0 {
        return ideal.to_vec();
    }
    (0..lv - 1)
        .map(|i| {
            let v = intercept + slope * (i as f64 + 0.5);
            v.round().clamp(0.0, 255.0) as u8
        })
        .collect()
}

/// 用格式信息校正几何；失败返回 `None`
fn corrected_geometry(
    pixels: &[u8],
    img_width: i32,
    img_height: i32,
    loc: &FrameLocation,
) -> Option<(crate::common::types::FormatInfo, FrameLocation)> {
    base::decode_format_info_with_geometry(pixels, img_width, img_height, loc)
}

/// 采样网格平移：非整数缩放 + 视频压缩会让模块中心估计偏 ~1px，
/// 边界模块采到相邻色导致个别比特翻转（控制帧无 RS，1 bit 错即失败）。
fn shift_loc(loc: &FrameLocation, dx: i32, dy: i32) -> FrameLocation {
    let mut out = loc.clone();
    let (dx, dy) = (dx as f64, dy as f64);
    out.tl.center_x += dx;
    out.tl.center_y += dy;
    out.tr.center_x += dx;
    out.tr.center_y += dy;
    out.bl.center_x += dx;
    out.bl.center_y += dy;
    out
}

/// 控制帧解码最多尝试的拷贝份数（数据区按单份模块序列循环铺满）
const MAX_CONTROL_COPIES: usize = 8;

/// 解码控制帧载荷：数据区是单份 payload 循环铺满（空间冗余），
/// 逐份解码并用控制帧 CRC 校验，任一份通过即返回。
fn decode_control_payload(
    pixels: &[u8],
    img_width: i32,
    img_height: i32,
    loc: &FrameLocation,
    payload_len: usize,
) -> OptransResult<ControlFrame> {
    let config = GrayEncodingConfig::new(GUIDE_GRAY_LEVELS)?;
    let bits = config.bits_per_module() as usize;
    let modules_per_copy = (payload_len * 8).div_ceil(bits).max(1);
    let n_w = loc.modules_w as usize;
    let n_h = loc.modules_h as usize;
    let mode = EncodingMode::Gray(GUIDE_GRAY_LEVELS);
    let mut best_err = None;
    // 先按新版布局（排除 finder 静区）解码；全部失败再按旧版布局
    // （静区也承载数据，兼容 0.29.0-beta.1 的稀疏帧）重试。
    for (skip_quiet, data_modules) in [
        (true, crate::encoder::render::data_module_count(n_w, n_h)),
        (
            false,
            crate::encoder::render::legacy_data_module_count(n_w, n_h),
        ),
    ] {
        let total_copies = data_modules / modules_per_copy;
        if total_copies == 0 {
            continue;
        }
        let tries = total_copies.min(MAX_CONTROL_COPIES);
        for k in 0..tries {
            // 均匀分布取样：首份在帧顶、末份在帧底（避开格式区），
            // 局部损伤（顶部边缘/压缩块）不会让所有拷贝一起失败。
            let copy_idx = if tries == 1 {
                0
            } else {
                k * (total_copies - 1) / (tries - 1)
            };
            let start = copy_idx * modules_per_copy;
            let slice = extract::extract_data_modules_range(
                pixels,
                img_width,
                img_height,
                loc,
                start,
                modules_per_copy,
                &mode,
                skip_quiet,
            );
            if slice.len() < modules_per_copy {
                continue;
            }
            let thresholds = fitted_thresholds(&slice, GUIDE_GRAY_LEVELS, &config.thresholds);
            let decoded =
                extract::decode_gray_n(&slice, GUIDE_GRAY_LEVELS, &thresholds, payload_len);
            let payload = mask::apply_mask(&decoded);
            match ControlFrame::parse(&payload) {
                Ok(cf) => return Ok(cf),
                Err(e) => best_err = Some(e),
            }
        }
    }
    Err(best_err.unwrap_or_else(|| OptransError::FrameDecode("控制帧解码失败".to_string())))
}

/// 解码控制帧
pub fn decode_control(
    pixels: &[u8],
    img_width: i32,
    img_height: i32,
    loc: &FrameLocation,
) -> OptransResult<ControlFrame> {
    let (info, geo) = corrected_geometry(pixels, img_width, img_height, loc)
        .ok_or_else(|| OptransError::InvalidFormatInfo("未找到有效格式信息".to_string()))?;
    if info.frame_type != FrameType::Meta {
        return Err(OptransError::FrameDecode(format!(
            "不是控制帧: {:?}",
            info.frame_type
        )));
    }
    let payload_len = info.payload_bytes as usize;
    if payload_len == 0 || payload_len > MAX_CONTROL_BYTES {
        return Err(OptransError::FrameDecode(format!(
            "控制帧载荷长度非法: {}",
            payload_len
        )));
    }

    let mut best_err = None;
    // 先原位置扫 modules_h；全部失败再按 3×3 网格平移重试
    for (dx, dy) in [
        (0i32, 0i32),
        (-1, -1),
        (-1, 0),
        (0, -1),
        (1, 0),
        (0, 1),
        (1, 1),
        (1, -1),
        (-1, 1),
    ] {
        let shifted = shift_loc(&geo, dx, dy);
        for delta in 0..=6i32 {
            for sign in [0i32, 1, -1] {
                if delta == 0 && sign != 0 {
                    continue;
                }
                let cand_h = shifted.modules_h as i32 + sign * delta;
                if cand_h < 14 {
                    continue;
                }
                let cand = base::with_geometry(&shifted, shifted.modules_w, cand_h as u32);
                match decode_control_payload(pixels, img_width, img_height, &cand, payload_len) {
                    Ok(cf) => return Ok(cf),
                    Err(e) => best_err = Some(e),
                }
                if delta == 0 {
                    break;
                }
            }
        }
    }
    Err(best_err.unwrap_or_else(|| OptransError::FrameDecode("控制帧解码失败".to_string())))
}

/// 解码后的数据帧
pub struct DecodedData {
    pub tiles: Vec<Tile>,
    pub bad_tiles: usize,
    pub gray_hist: [u8; 8],
    pub payload_bytes: usize,
}

impl DecodedData {
    pub fn total_tiles(&self) -> u16 {
        (self.tiles.len() + self.bad_tiles).min(u16::MAX as usize) as u16
    }
}

/// 解码数据帧（tile CRC 裁决几何误差）
pub fn decode_data(
    pixels: &[u8],
    img_width: i32,
    img_height: i32,
    loc: &FrameLocation,
    gray_levels: u32,
    symbol_wire: usize,
) -> OptransResult<DecodedData> {
    let (info, geo) = corrected_geometry(pixels, img_width, img_height, loc)
        .ok_or_else(|| OptransError::InvalidFormatInfo("未找到有效格式信息".to_string()))?;
    if info.frame_type != FrameType::Data {
        return Err(OptransError::FrameDecode(format!(
            "不是数据帧: {:?}",
            info.frame_type
        )));
    }
    let payload_len = info.payload_bytes as usize;
    if payload_len < TILE_HEADER_LEN {
        return Err(OptransError::FrameDecode(format!(
            "数据帧载荷过短: {}",
            payload_len
        )));
    }

    let mut best: Option<DecodedData> = None;
    for delta in 0..=6i32 {
        for sign in [0i32, 1, -1] {
            if delta == 0 && sign != 0 {
                continue;
            }
            let cand_h = geo.modules_h as i32 + sign * delta;
            if cand_h < 14 {
                continue;
            }
            let cand = base::with_geometry(&geo, geo.modules_w, cand_h as u32);
            if let Ok(raw) = decode_payload_raw(
                pixels,
                img_width,
                img_height,
                &cand,
                payload_len,
                gray_levels,
            ) {
                let (tiles, bad) = Tile::parse_all(&raw.payload, symbol_wire);
                let result = DecodedData {
                    tiles,
                    bad_tiles: bad,
                    gray_hist: raw.gray_hist,
                    payload_bytes: payload_len,
                };
                let better = best
                    .as_ref()
                    .map(|b| result.tiles.len() > b.tiles.len())
                    .unwrap_or(true);
                if better {
                    best = Some(result);
                }
                if best.as_ref().map(|b| b.tiles.len()).unwrap_or(0) > 0 {
                    return Ok(best.unwrap());
                }
            }
            if delta == 0 {
                break;
            }
        }
    }
    best.ok_or_else(|| OptransError::FrameDecode("数据帧解码失败".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::{FinderPattern, FormatInfo};
    use crate::protocol::frame::Phase;
    use crate::protocol::render::{geometry, guide_geometry, render_control, render_data};

    fn loc_for(area: (u32, u32), mp: u32, n_w: u32, n_h: u32) -> FrameLocation {
        let _ = area;
        let f = |cx: f64, cy: f64| FinderPattern {
            center_x: cx,
            center_y: cy,
            module_size: mp as f64,
        };
        FrameLocation {
            tl: f(3.5 * mp as f64, 3.5 * mp as f64),
            tr: f((n_w as f64 - 3.5) * mp as f64, 3.5 * mp as f64),
            bl: f(3.5 * mp as f64, (n_h as f64 - 3.5) * mp as f64),
            modules_per_side: n_w.max(n_h),
            modules_w: n_w,
            modules_h: n_h,
            module_pixels: mp,
        }
    }

    #[test]
    fn control_roundtrip_through_pixels() {
        let area = (800, 600);
        let cf = ControlFrame::new(Phase::Commit, vec![1, 2, 3, 4, 5]);
        let pixels = render_control(&cf, 7, area).unwrap();
        let geo = guide_geometry(area).unwrap();
        let (w, h) = geo.frame_px();
        let loc = loc_for(area, 4, geo.modules_w, geo.modules_h);
        let parsed = decode_control(&pixels, w as i32, h as i32, &loc).unwrap();
        assert_eq!(parsed, cf);
    }

    #[test]
    fn control_fills_data_area_and_survives_top_row_damage() {
        let area = (800, 600);
        let cf = ControlFrame::new(Phase::Handshake, vec![0x5Au8; 100]);
        let mut pixels = render_control(&cf, 3, area).unwrap();
        let geo = guide_geometry(area).unwrap();
        let (w, h) = geo.frame_px();
        let w = w as usize;
        let h = h as usize;

        // 中间区域不再是纯白：单份载荷循环铺满数据区
        let mut non_white = 0usize;
        let mut total = 0usize;
        for y in (h / 4)..(h * 3 / 4) {
            for x in (w / 4)..(w * 3 / 4) {
                let i = (y * w + x) * 4;
                total += 1;
                if pixels[i] < 240 {
                    non_white += 1;
                }
            }
        }
        assert!(
            non_white * 10 > total,
            "中间区域几乎全白: {}/{}",
            non_white,
            total
        );

        // 损坏顶部一行数据模块（不含两侧 finder），其余拷贝仍应解出
        let mp = geo.module_pixels as usize;
        let s = 7 * mp;
        for y in 0..mp {
            for x in s..(w - s) {
                let i = (y * w + x) * 4;
                pixels[i] = 255;
                pixels[i + 1] = 255;
                pixels[i + 2] = 255;
            }
        }
        let loc = loc_for(area, 4, geo.modules_w, geo.modules_h);
        let parsed = decode_control(&pixels, w as i32, h as i32, &loc).unwrap();
        assert_eq!(parsed, cf);
    }

    #[test]
    fn data_roundtrip_through_pixels() {
        use crate::protocol::probe::Params;
        let area = (800, 600);
        let params = Params::new(4, 8);
        let geo = geometry(area, 4).unwrap();
        let tile = Tile {
            session_tag: 0x1234,
            volume_id: 0,
            source_block: 3,
            first_symbol: 42,
            count: 1,
            symbols: vec![9u8; 64],
        };
        let payload = tile.encode();
        let pixels = render_data(&payload, 9, area, &params).unwrap();
        let (w, h) = geo.frame_px();
        let loc = loc_for(area, 4, geo.modules_w, geo.modules_h);
        let d = decode_data(&pixels, w as i32, h as i32, &loc, 8, 64).unwrap();
        assert_eq!(d.tiles.len(), 1);
        assert_eq!(d.bad_tiles, 0);
        assert_eq!(d.tiles[0], tile);
    }

    #[test]
    fn control_rejects_non_meta_frame() {
        let area = (400, 400);
        let geo = geometry(area, 4).unwrap();
        let payload = vec![1u8; 20];
        let info = FormatInfo {
            frame_type: FrameType::Data,
            frame_sequence: 1,
            block_index: 0,
            total_blocks: 0,
            payload_bytes: 20,
            encoding_mode_bit: 1,
        };
        let frame = crate::encoder::frame::Frame {
            format_info: info,
            encoded_payload: payload,
        };
        let cfg = GrayEncodingConfig::new(8).unwrap();
        let pixels = crate::encoder::render::render_frame_default(
            &frame,
            4,
            geo.modules_w,
            geo.modules_h,
            &cfg,
            false,
        );
        let (w, h) = geo.frame_px();
        let loc = loc_for(area, 4, geo.modules_w, geo.modules_h);
        assert!(decode_control(&pixels, w as i32, h as i32, &loc).is_err());
    }
}
