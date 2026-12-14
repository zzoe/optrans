//! 发送端屏上进度指示
//!
//! 顶部 UI 带（高 `UI_BAND_PX`）内画一条进度条：
//! - 整条宽度代表「待发送帧数」（数据帧 + 校验帧）；
//! - 绿色覆盖已发送帧数；
//! - 若已收到接收端反馈，红色短竖线标出缺口位置（按块号映射到帧位置）；
//! - 条下方居中写「已发送/总数」。
//!
//! 设计约束：**不能污染帧边距的静默区**。接收端 finder 垂直扫描会探出帧
//! 边界约 6px，所以 UI 带与帧之间必须保留整段 `FRAME_MARGIN_PX_DEFAULT`。
//! 因此窗口高度 = UI 带 + 边距 + 帧 + 边距，UI 带高度从帧容量中扣除。
//!
//! 该模块只负责往 RGBA 缓冲里写像素，不依赖平台 API，便于单测。

/// UI 带内的进度条纵向位置（像素）
const BAR_Y: usize = 2;
/// 进度条高度（像素）
const BAR_H: usize = 8;
/// 文字行顶部（像素）
const TEXT_Y: usize = 12;
/// 点阵字模宽/高（字符格）
const GLYPH_W: usize = 3;
const GLYPH_H: usize = 5;
/// 字模放大倍数
const SCALE: usize = 2;
/// 字符间距（放大后的像素）
const GLYPH_GAP: usize = 2;

/// 底色（UI 带背景）
const BG: (u8, u8, u8) = (0, 0, 0);
/// 进度条轨道
const TRACK: (u8, u8, u8) = (48, 48, 48);
/// 已完成部分
const DONE: (u8, u8, u8) = (0, 190, 90);
/// 缺口标记
const MISSING: (u8, u8, u8) = (225, 45, 45);
/// 文字
const TEXT: (u8, u8, u8) = (235, 235, 235);

/// 3×5 点阵字模：每行 3 位，高位在左
fn glyph(c: char) -> Option<[u8; GLYPH_H]> {
    let rows = match c {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b010, 0b010, 0b010, 0b010],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b010, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        '/' => [0b001, 0b001, 0b010, 0b100, 0b100],
        ' ' => [0b000, 0b000, 0b000, 0b000, 0b000],
        _ => return None,
    };
    Some(rows)
}

/// 往 RGBA 缓冲写一个像素（越界忽略）
#[inline]
fn put(buf: &mut [u8], win_w: usize, band_h: usize, x: usize, y: usize, c: (u8, u8, u8)) {
    if x >= win_w || y >= band_h {
        return;
    }
    let idx = (y * win_w + x) * 4;
    if idx + 3 < buf.len() {
        buf[idx] = c.0;
        buf[idx + 1] = c.1;
        buf[idx + 2] = c.2;
        buf[idx + 3] = 255;
    }
}

/// 填充矩形（含左闭右开）
fn fill_rect(
    buf: &mut [u8],
    win_w: usize,
    band_h: usize,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
    c: (u8, u8, u8),
) {
    for y in y0..y1.min(band_h) {
        for x in x0..x1.min(win_w) {
            put(buf, win_w, band_h, x, y, c);
        }
    }
}

/// 画一个字符串（居中于 `center_x`），返回实际宽度
fn draw_text(
    buf: &mut [u8],
    win_w: usize,
    band_h: usize,
    text: &str,
    center_x: usize,
) -> usize {
    let advance = GLYPH_W * SCALE + GLYPH_GAP;
    let total_w = text.chars().count() * advance;
    let mut x0 = center_x.saturating_sub(total_w / 2);
    for ch in text.chars() {
        if let Some(rows) = glyph(ch) {
            for (gy, bits) in rows.iter().enumerate() {
                for gx in 0..GLYPH_W {
                    if bits & (1 << (GLYPH_W - 1 - gx)) != 0 {
                        for sy in 0..SCALE {
                            for sx in 0..SCALE {
                                put(
                                    buf,
                                    win_w,
                                    band_h,
                                    x0 + gx * SCALE + sx,
                                    TEXT_Y + gy * SCALE + sy,
                                    TEXT,
                                );
                            }
                        }
                    }
                }
            }
        }
        x0 += advance;
    }
    total_w
}

/// 进度条要显示的状态
pub struct ProgressView<'a> {
    /// 已发送帧数（含重传帧，不超过 `total`）
    pub sent: u32,
    /// 待发送总帧数（数据帧 + 校验帧）
    pub total: u32,
    /// 接收端反馈的缺失块号（已按块号映射到帧位置；空表示无反馈/无缺口）
    pub missing_blocks: &'a [u32],
    /// 数据块总数（用于把块号映射到条上的位置）
    pub total_blocks: u32,
}

/// 把进度带画进 RGBA 缓冲（`buf` 为整窗缓冲，函数只写前 `band_h` 行）
pub fn draw(buf: &mut [u8], win_w: usize, band_h: usize, view: &ProgressView) {
    // 背景
    fill_rect(buf, win_w, band_h, 0, win_w, 0, band_h, BG);
    if win_w == 0 || band_h == 0 {
        return;
    }
    // 轨道
    fill_rect(buf, win_w, band_h, 0, win_w, BAR_Y, BAR_Y + BAR_H, TRACK);

    // 已完成部分
    let total = view.total.max(1) as u64;
    let sent = (view.sent as u64).min(total);
    let done_w = ((win_w as u64 * sent) / total) as usize;
    fill_rect(buf, win_w, band_h, 0, done_w, BAR_Y, BAR_Y + BAR_H, DONE);

    // 缺口标记：块号 → 条上位置。数据帧与块基本一一对应（每帧 1 块），
    // 按块号比例定位即可直观反映「缺在传输进度的哪一段」。
    if view.total_blocks > 0 {
        for &b in view.missing_blocks {
            let pos = ((win_w as u64 * b as u64) / view.total_blocks as u64) as usize;
            let x0 = pos.min(win_w.saturating_sub(1));
            let x1 = (x0 + 3).min(win_w);
            fill_rect(buf, win_w, band_h, x0, x1, BAR_Y, BAR_Y + BAR_H, MISSING);
        }
    }

    // 文字：已发送/总数
    let text = format!("{}/{}", view.sent, view.total);
    draw_text(buf, win_w, band_h, &text, win_w / 2);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn band(w: usize, h: usize) -> Vec<u8> {
        vec![0u8; w * h * 4]
    }

    #[test]
    fn draws_green_proportion() {
        let (w, h) = (100usize, 26usize);
        let mut buf = band(w, h);
        draw(
            &mut buf,
            w,
            h,
            &ProgressView {
                sent: 50,
                total: 100,
                missing_blocks: &[],
                total_blocks: 100,
            },
        );
        let px = |x: usize, y: usize| {
            let i = (y * w + x) * 4;
            (buf[i], buf[i + 1], buf[i + 2])
        };
        assert_eq!(px(10, BAR_Y + 1), DONE, "左半应为已完成色");
        assert_eq!(px(80, BAR_Y + 1), TRACK, "右半应为轨道色");
    }

    #[test]
    fn marks_missing_blocks() {
        let (w, h) = (100usize, 26usize);
        let mut buf = band(w, h);
        let missing = [80u32];
        draw(
            &mut buf,
            w,
            h,
            &ProgressView {
                sent: 100,
                total: 100,
                missing_blocks: &missing,
                total_blocks: 100,
            },
        );
        let i = ((BAR_Y + 1) * w + 80) * 4;
        assert_eq!((buf[i], buf[i + 1], buf[i + 2]), MISSING);
    }

    #[test]
    fn zero_total_does_not_panic() {
        let (w, h) = (40usize, 26usize);
        let mut buf = band(w, h);
        draw(
            &mut buf,
            w,
            h,
            &ProgressView {
                sent: 0,
                total: 0,
                missing_blocks: &[],
                total_blocks: 0,
            },
        );
    }

    #[test]
    fn glyphs_cover_digits_and_slash() {
        for c in "0123456789/".chars() {
            assert!(glyph(c).is_some(), "缺字模: {c}");
        }
    }
}
