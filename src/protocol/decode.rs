//! 0.29 帧解码（控制帧免 RS；数据帧 tile 经 RS(255,217) 帧内纠错）
//!
//! 格式信息仍然带 CRC，用来校正 `modules_w`；`modules_h` 没有可校验信息，
//! 用报文 CRC（控制帧）或 RS 纠错 + tile CRC 成功率作为裁决，失败时做小范围扫描。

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

/// 解码一帧原始载荷（不做 RS），返回多组候选阈值解出的结果，
/// 由上层 tile CRC 裁决（数据帧没有控制帧那样 CRC 内嵌的逐份校验）。
pub fn decode_payload_raw_candidates(
    pixels: &[u8],
    img_width: i32,
    img_height: i32,
    loc: &FrameLocation,
    payload_bytes: usize,
    gray_levels: u32,
    window_override: Option<i32>,
) -> OptransResult<Vec<RawFrame>> {
    if payload_bytes == 0 {
        return Ok(vec![RawFrame {
            payload: Vec::new(),
            gray_hist: [0u8; 8],
        }]);
    }
    let config = GrayEncodingConfig::new(gray_levels)?;
    let bits = config.bits_per_module() as usize;
    let modules_needed = (payload_bytes * 8).div_ceil(bits);
    let mode = EncodingMode::Gray(gray_levels);
    let values = extract::extract_data_modules_range_window(
        pixels,
        img_width,
        img_height,
        loc,
        0,
        modules_needed,
        &mode,
        true,
        window_override,
    );
    if values.len() < modules_needed {
        return Err(OptransError::FrameDecode(format!(
            "数据模块不足: 需要 {}，实际 {}",
            modules_needed,
            values.len()
        )));
    }
    let relevant = &values[..modules_needed];
    let hist = histogram(relevant);
    let mut out = Vec::new();
    for thresholds in threshold_candidates(relevant, gray_levels, &config.thresholds) {
        let decoded = extract::decode_gray_n(relevant, gray_levels, &thresholds, payload_bytes);
        out.push(RawFrame {
            payload: mask::apply_mask(&decoded),
            gray_hist: hist,
        });
    }
    Ok(out)
}

/// 0.29 阈值标定：生成若干组候选阈值
///
/// 视频压缩/色彩管理（gamma、Display P3→DeviceRGB）会让电平间距不再等距
/// （gamma 1.5 下最低两级 0/36 被压到 0/13）。旧实现把簇心按「理想等距位置」
/// 编号再线性回归，编号错位后阈值整体偏移，控制帧魔数直接错乱。
///
/// 这里给出两组候选，由控制帧 CRC 裁决：
/// 1. 一维 k-means 精确划分成 lv 个连续簇，取相邻实测簇心中点（不依赖线性）；
/// 2. 间隙聚类 + 理想等距回归（小载荷缺电平时的正确解，如 12 字节控制帧只
///    采样 32 个模块，某些电平根本未出现，k-means 强行分成 lv 簇会劈裂真簇）。
fn threshold_candidates(values: &[u8], levels: u32, ideal: &[u8]) -> Vec<Vec<u8>> {
    let lv = levels as usize;
    if lv < 2 || values.is_empty() {
        return vec![ideal.to_vec()];
    }
    let mut counts = [0u32; 256];
    for &v in values {
        counts[v as usize] += 1;
    }
    let pts: Vec<(f64, f64)> = (0..256usize)
        .filter(|&v| counts[v] > 0)
        .map(|v| (v as f64, counts[v] as f64))
        .collect();

    let mut out: Vec<Vec<u8>> = Vec::new();
    let push = |t: Vec<u8>, out: &mut Vec<Vec<u8>>| {
        if !out.contains(&t) {
            out.push(t);
        }
    };

    if pts.len() >= lv {
        let means = kmeans_1d_means(&pts, lv);
        if let Some(means) = means {
            let t: Vec<u8> = (0..lv - 1)
                .map(|i| ((means[i] + means[i + 1]) / 2.0).round().clamp(0.0, 255.0) as u8)
                .collect();
            push(t, &mut out);
        }
    }
    if let Some(t) = quantile_kmeans_thresholds(&counts, lv) {
        push(t, &mut out);
    }
    if let Some(t) = linear_fitted_thresholds(&counts, lv) {
        push(t, &mut out);
    }
    push(ideal.to_vec(), &mut out);
    out
}

/// 0.28 的阈值标定：2%/98% 分位定黑/白范围，等距初始化后 Lloyd 迭代，
/// 相邻簇心中点作判界。与 DP k-means 互为兜底（噪声重叠导致簇被劈裂时
/// Lloyd 从等距初值出发通常落在真实电平上）。
fn quantile_kmeans_thresholds(counts: &[u32; 256], lv: usize) -> Option<Vec<u8>> {
    if lv < 2 {
        return None;
    }
    let total: u32 = counts.iter().sum();
    if total == 0 {
        return None;
    }
    let quantile = |q: f64| -> f64 {
        let target = (total as f64 * q).max(1.0) as u32;
        let mut acc = 0u32;
        for (v, &n) in counts.iter().enumerate() {
            acc += n;
            if acc >= target {
                return v as f64;
            }
        }
        255.0
    };
    let lo = quantile(0.02);
    let hi = quantile(0.98);
    if hi - lo < 32.0 {
        return None;
    }
    let mut centers: Vec<f64> = (0..lv)
        .map(|i| lo + (hi - lo) * i as f64 / (lv - 1) as f64)
        .collect();
    for _ in 0..8 {
        let mut sums = vec![0.0f64; lv];
        let mut weights = vec![0.0f64; lv];
        for (v, &n) in counts.iter().enumerate() {
            if n == 0 {
                continue;
            }
            let val = v as f64;
            let mut best = 0usize;
            let mut best_d = f64::MAX;
            for (i, &c) in centers.iter().enumerate() {
                let d = (val - c).abs();
                if d < best_d {
                    best_d = d;
                    best = i;
                }
            }
            sums[best] += val * n as f64;
            weights[best] += n as f64;
        }
        for i in 0..lv {
            if weights[i] > 0.0 {
                centers[i] = sums[i] / weights[i];
            }
        }
    }
    centers.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some(
        (0..lv - 1)
            .map(|i| {
                ((centers[i] + centers[i + 1]) / 2.0)
                    .round()
                    .clamp(0.0, 255.0) as u8
            })
            .collect(),
    )
}

/// 间隙聚类 + 理想等距回归（缺电平场景用）：簇心 → 最近电平序号，
/// 加权最小二乘拟合 (序号, 电平值)，阈值取相邻电平中点
fn linear_fitted_thresholds(counts: &[u32; 256], lv: usize) -> Option<Vec<u8>> {
    let max_gap = ((255.0 / (lv - 1) as f64) * 0.35).max(3.0);
    let mut clusters: Vec<(f64, f64)> = Vec::new(); // (加权和, 权重)
    let mut prev: Option<usize> = None;
    for (v, &n) in counts.iter().enumerate() {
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
        return None;
    }
    let mean_x = sum_x / n;
    let mean_y = sum_y / n;
    let var = sum_xx / n - mean_x * mean_x;
    if var <= f64::EPSILON {
        return None;
    }
    let slope = (sum_xy / n - mean_x * mean_y) / var;
    let intercept = mean_y - slope * mean_x;
    if !slope.is_finite() || !intercept.is_finite() || slope <= 1.0 {
        return None;
    }
    Some(
        (0..lv - 1)
            .map(|i| {
                let v = intercept + slope * (i as f64 + 0.5);
                v.round().clamp(0.0, 255.0) as u8
            })
            .collect(),
    )
}

/// 一维加权 k-means 精确划分（动态规划）：把有序灰度点分成 k 个连续簇，
/// 最小化簇内平方误差，返回各簇加权均值（升序）。
fn kmeans_1d_means(pts: &[(f64, f64)], k: usize) -> Option<Vec<f64>> {
    let m = pts.len();
    if k == 0 || m < k {
        return None;
    }
    let mut pw = vec![0.0f64; m + 1];
    let mut pwx = vec![0.0f64; m + 1];
    let mut pwx2 = vec![0.0f64; m + 1];
    for (i, &(x, w)) in pts.iter().enumerate() {
        pw[i + 1] = pw[i] + w;
        pwx[i + 1] = pwx[i] + w * x;
        pwx2[i + 1] = pwx2[i] + w * x * x;
    }
    let cost = |j: usize, i: usize| -> f64 {
        let w = pw[i] - pw[j];
        if w <= 0.0 {
            return 0.0;
        }
        let sx = pwx[i] - pwx[j];
        let sx2 = pwx2[i] - pwx2[j];
        (sx2 - sx * sx / w).max(0.0)
    };
    let mut dp = vec![vec![f64::INFINITY; m + 1]; k + 1];
    let mut prev = vec![vec![0usize; m + 1]; k + 1];
    dp[0][0] = 0.0;
    for g in 1..=k {
        for i in g..=m {
            for j in (g - 1)..i {
                let c = dp[g - 1][j] + cost(j, i);
                if c < dp[g][i] {
                    dp[g][i] = c;
                    prev[g][i] = j;
                }
            }
        }
    }
    if !dp[k][m].is_finite() {
        return None;
    }
    let mut bounds = vec![0usize; k + 1];
    bounds[k] = m;
    for g in (1..=k).rev() {
        bounds[g - 1] = prev[g][bounds[g]];
    }
    let mut means = Vec::with_capacity(k);
    for g in 0..k {
        let (j, i) = (bounds[g], bounds[g + 1]);
        let w = pw[i] - pw[j];
        if w <= 0.0 {
            return None;
        }
        means.push((pwx[i] - pwx[j]) / w);
    }
    Some(means)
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
            let slice = extract::extract_data_modules_range_window(
                pixels,
                img_width,
                img_height,
                loc,
                start,
                modules_per_copy,
                &mode,
                skip_quiet,
                None,
            );
            if slice.len() < modules_per_copy {
                continue;
            }
            let candidates = threshold_candidates(&slice, GUIDE_GRAY_LEVELS, &config.thresholds);
            for thresholds in &candidates {
                let decoded =
                    extract::decode_gray_n(&slice, GUIDE_GRAY_LEVELS, thresholds, payload_len);
                let payload = mask::apply_mask(&decoded);
                match ControlFrame::parse(&payload) {
                    Ok(cf) => return Ok(cf),
                    Err(e) => best_err = Some(e),
                }
            }
        }
    }
    Err(best_err.unwrap_or_else(|| OptransError::FrameDecode("控制帧解码失败".to_string())))
}

/// 生成 modules_h 候选序列（按宽度修正比例折算初值 + 两侧扫描）
///
/// 格式信息把 modules_w 修正后，modules_h 的定位估计通常存在同比例误差
/// （gamma/缩放/阈值偏差会同时放大两个方向的模块尺寸估计）。按宽度修正
/// 比例折算 h 初值，再在其两侧扫描，避免固定 ±6 漏掉真值。
fn geometry_h_candidates(loc: &FrameLocation, geo: &FrameLocation, scan: i32) -> Vec<u32> {
    let w_ratio = if loc.modules_w > 7 && geo.modules_w != loc.modules_w {
        (geo.modules_w as f64 - 7.0) / (loc.modules_w as f64 - 7.0)
    } else {
        1.0
    };
    let base_h = if (w_ratio - 1.0).abs() > 0.005 {
        (7.0 + (geo.modules_h as f64 - 7.0) * w_ratio).round() as i32
    } else {
        geo.modules_h as i32
    };
    let mut out: Vec<u32> = Vec::new();
    let push_h = |v: i32, out: &mut Vec<u32>| {
        if v >= 14 && !out.contains(&(v as u32)) {
            out.push(v as u32);
        }
    };
    push_h(base_h, &mut out);
    for delta in 1..=scan {
        push_h(base_h + delta, &mut out);
        push_h(base_h - delta, &mut out);
    }
    if base_h != geo.modules_h as i32 {
        push_h(geo.modules_h as i32, &mut out);
        for delta in 1..=scan {
            push_h(geo.modules_h as i32 + delta, &mut out);
            push_h(geo.modules_h as i32 - delta, &mut out);
        }
    }
    out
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

    let h_cands = geometry_h_candidates(loc, &geo, 10);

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
        for &cand_h in &h_cands {
            let cand = base::with_geometry(&shifted, shifted.modules_w, cand_h);
            match decode_control_payload(pixels, img_width, img_height, &cand, payload_len) {
                Ok(cf) => return Ok(cf),
                Err(e) => best_err = Some(e),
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
    // payload_bytes 记录的是 RS 编码前的 tile 原始长度；
    // 实际写入数据模块的是 RS 编码后的长度（4 字节长度头 + 255 字节整块）。
    let encoded_len = crate::common::reed_solomon_utils::rs_encoded_size(payload_len);
    let rs = crate::decoder::reed_solomon::RsDecoder::new();

    let h_cands = geometry_h_candidates(loc, &geo, 10);
    let base_h = h_cands[0];

    // 采样窗口候选：m≥7 默认 5×5（0.28 在 8px 模块下的成功配置），
    // 其余窗口用 RS 严格纠错裁决，兼容定位偏移 / 2.02x 缩放等边界场景。
    let ms = extract::mean_module_size(&geo);
    let auto_w = extract::gray_sample_window(ms);
    let mut full_windows = vec![auto_w];
    let mut others: Vec<i32> = [5, 3, 2, 1].into_iter().filter(|&w| w != auto_w).collect();
    others.sort_by_key(|&w| (w - auto_w).abs());
    full_windows.extend(others);
    let primary_windows: Vec<i32> = full_windows.iter().copied().take(2).collect();

    let mk = |dx: i32, dy: i32, h: u32| -> FrameLocation {
        let shifted = shift_loc(&geo, dx, dy);
        base::with_geometry(&shifted, shifted.modules_w, h)
    };
    let mut trials: Vec<(FrameLocation, Vec<i32>)> = Vec::new();
    let mut seen: Vec<(i32, i32, u32)> = Vec::new();
    let mut push =
        |dx: i32, dy: i32, h: u32, windows: &[i32], trials: &mut Vec<(FrameLocation, Vec<i32>)>| {
            if seen.contains(&(dx, dy, h)) {
                return;
            }
            seen.push((dx, dy, h));
            trials.push((mk(dx, dy, h), windows.to_vec()));
        };

    // Tier 0：基准几何，全部窗口
    push(0, 0, base_h, &full_windows, &mut trials);
    // Tier 1：基准几何 ±1px 平移（定位中心偏 1px 时 5×5 会采到邻模块）
    for (dx, dy) in [
        (-1i32, 0i32),
        (1, 0),
        (0, -1),
        (0, 1),
        (-1, -1),
        (1, 1),
        (-1, 1),
        (1, -1),
    ] {
        push(dx, dy, base_h, &primary_windows, &mut trials);
    }
    // Tier 2：基准几何 ±1..4 模块高度误差
    for delta in 1..=4i32 {
        for h in [base_h as i32 + delta, base_h as i32 - delta] {
            if h >= 14 {
                push(0, 0, h as u32, &primary_windows, &mut trials);
            }
        }
    }
    // Tier 3：其余 modules_h 候选（±5..±10 及按宽度比例折算的另一组）
    for &h in &h_cands {
        push(0, 0, h, &[auto_w], &mut trials);
    }

    let mut best: Option<DecodedData> = None;
    let mut rs_failed = 0usize;
    let mut first_rs_err: Option<String> = None;
    for (cand, windows) in &trials {
        for &win in windows {
            let Ok(raws) = decode_payload_raw_candidates(
                pixels,
                img_width,
                img_height,
                cand,
                encoded_len,
                gray_levels,
                Some(win),
            ) else {
                continue;
            };
            // 多组候选阈值（k-means / quantile-kmeans / 线性回归 / 理想等距）
            // 逐组 RS 纠错后交给 tile CRC 裁决
            for raw in raws {
                let tile_bytes = match rs.decode_with_len(&raw.payload, payload_len) {
                    Ok(b) => b,
                    Err(e) => {
                        rs_failed += 1;
                        if first_rs_err.is_none() {
                            first_rs_err = Some(e.to_string());
                        }
                        continue;
                    }
                };
                let (tiles, bad) = Tile::parse_all(&tile_bytes, symbol_wire);
                let n_tiles = tiles.len();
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
                if n_tiles > 0 {
                    return Ok(best.unwrap());
                }
            }
        }
    }
    let detail = first_rs_err
        .map(|e| format!("，首个错误: {}", e))
        .unwrap_or_default();
    match best {
        Some(b) if !b.tiles.is_empty() => Ok(b),
        Some(b) => Err(OptransError::FrameDecode(format!(
            "数据帧 0 个有效 tile（坏 CRC {} 个，RS 纠错失败 {} 组{}）",
            b.bad_tiles, rs_failed, detail
        ))),
        None => Err(OptransError::FrameDecode(format!(
            "数据帧解码失败（RS 纠错失败 {} 组{}）",
            rs_failed, detail
        ))),
    }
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
