//! 探测候选、评分、自适应
//!
//! 探测阶段只关心三件事：候选参数能否解出（tile_valid / tile_total）、
//! 每帧有效载荷多大（usable_bytes）、以及帧间隔多长（elapsed_ms）。
//! 评分 = 可用字节/毫秒 × 有效率。

use crate::protocol::{GUIDE_COLOR, GUIDE_GRAY_LEVELS, GUIDE_MODULE_PIXELS};

/// 数据区参数
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Params {
    pub module_pixels: u8,
    pub gray_levels: u8,
    /// 0 = 亮度（beta.1 只实现 Luma）
    pub color: u8,
}

impl Params {
    pub fn guide() -> Self {
        Self {
            module_pixels: GUIDE_MODULE_PIXELS as u8,
            gray_levels: GUIDE_GRAY_LEVELS as u8,
            color: GUIDE_COLOR,
        }
    }

    pub fn new(module_pixels: u8, gray_levels: u8) -> Self {
        Self {
            module_pixels,
            gray_levels,
            color: GUIDE_COLOR,
        }
    }

    /// 参数指纹（STAT 回显，防止串组）
    pub fn fingerprint(&self) -> u16 {
        ((self.module_pixels as u16) << 8) | self.gray_levels as u16
    }

    pub fn is_valid(&self) -> bool {
        (2..=16).contains(&self.module_pixels) && matches!(self.gray_levels, 2 | 4 | 8 | 16)
    }
}

/// 默认探测候选：P1（4px 4/8/16 级）→ P3（3px、2px 8/16 级）
///
/// P2 颜色探测在 beta.1 未启用（只做 Luma）。
pub fn candidates() -> Vec<Params> {
    vec![
        Params::new(4, 4),
        Params::new(4, 8),
        Params::new(4, 16),
        Params::new(3, 8),
        Params::new(3, 16),
        Params::new(2, 8),
        Params::new(2, 16),
    ]
}

/// 单组探测样本
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeSample {
    pub params: Params,
    pub usable_bytes: usize,
    pub elapsed_ms: u16,
    pub tile_valid: u16,
    pub tile_total: u16,
}

impl ProbeSample {
    pub fn valid_rate(&self) -> f64 {
        if self.tile_total == 0 {
            0.0
        } else {
            self.tile_valid as f64 / self.tile_total as f64
        }
    }

    /// 每毫秒有效字节 × 有效率
    pub fn score(&self) -> f64 {
        if self.elapsed_ms == 0 {
            return 0.0;
        }
        self.usable_bytes as f64 / self.elapsed_ms as f64 * self.valid_rate()
    }

    /// 每帧可承载的原始字节（用于比较容量档位）
    pub fn capacity(&self) -> usize {
        self.usable_bytes
    }
}

/// 选择最优参数。
///
/// 规则：
/// 1. 有效率 < 60% 的候选直接淘汰；
/// 2. 按容量从高到低检查，若某档有效率比最高容量档低超过 5 个百分点，
///    则不再考虑更低容量档（取上一档）；
/// 3. 在保留的候选里取评分最高者。
pub fn decide(samples: &[ProbeSample]) -> Option<ProbeSample> {
    let mut usable: Vec<ProbeSample> = samples
        .iter()
        .copied()
        .filter(|s| s.valid_rate() >= 0.6 && s.tile_total > 0)
        .collect();
    if usable.is_empty() {
        return None;
    }
    usable.sort_by(|a, b| b.capacity().cmp(&a.capacity()));
    let reference = usable[0].valid_rate();
    let mut best: Option<ProbeSample> = None;
    for (i, s) in usable.iter().enumerate() {
        if i > 0 && reference - s.valid_rate() > 0.05 {
            break;
        }
        if best.map(|b| s.score() > b.score()).unwrap_or(true) {
            best = Some(*s);
        }
    }
    best
}

/// P0：灰度直方图动态范围是否足够（至少跨 2 个 32 级区间）
pub fn gray_range_ok(hist: &[u8; 8]) -> bool {
    let mut lo = None;
    let mut hi = None;
    for (i, &n) in hist.iter().enumerate() {
        if n > 0 {
            lo.get_or_insert(i);
            hi = Some(i);
        }
    }
    match (lo, hi) {
        (Some(l), Some(h)) => h - l >= 1,
        _ => false,
    }
}

/// 帧间隔自适应：只调 interval（60–1000ms）
#[derive(Debug, Clone)]
pub struct IntervalController {
    interval_ms: u64,
    min_ms: u64,
    max_ms: u64,
}

impl Default for IntervalController {
    fn default() -> Self {
        Self::new(crate::protocol::DEFAULT_FRAME_INTERVAL_MS)
    }
}

impl IntervalController {
    pub fn new(initial: u64) -> Self {
        Self {
            interval_ms: initial.clamp(60, 1000),
            min_ms: 60,
            max_ms: 1000,
        }
    }

    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }

    /// 用一次报告的质量（0–100）与丢帧率更新间隔
    pub fn observe(&mut self, quality: u8, loss_rate: f64) -> u64 {
        if quality >= 85 && loss_rate < 0.05 {
            self.interval_ms = ((self.interval_ms as f64 * 0.9) as u64).max(self.min_ms);
        } else if quality < 60 || loss_rate > 0.15 {
            self.interval_ms = ((self.interval_ms as f64 * 1.25) as u64).min(self.max_ms);
        }
        self.interval_ms
    }
}

/// 冗余比例：`max(3%, 2 × loss)`
pub fn redundancy_percent(loss_rate: f64) -> f64 {
    (loss_rate * 2.0).max(0.03)
}

/// 每源块修复符号数（至少 3 个，最多 `cap`）
pub fn repair_count(k: u32, loss_rate: f64, cap: u32) -> u32 {
    let n = (k as f64 * redundancy_percent(loss_rate)).ceil() as u32;
    n.max(3).min(cap)
}

/// 连续低质量窗口计数：3 个窗口 tile_valid < 70% 触发回 H0
#[derive(Debug, Default, Clone)]
pub struct QualityWindow {
    low_windows: u8,
}

impl QualityWindow {
    /// 每个报告窗口调用一次；返回是否应重新握手
    pub fn observe(&mut self, tile_valid: u16, tile_total: u16) -> bool {
        let rate = if tile_total == 0 {
            1.0
        } else {
            tile_valid as f64 / tile_total as f64
        };
        if rate < 0.7 {
            self.low_windows = self.low_windows.saturating_add(1);
        } else {
            self.low_windows = 0;
        }
        self.low_windows >= 3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_prefers_higher_score_but_rejects_unstable() {
        let samples = [
            ProbeSample {
                params: Params::new(4, 16),
                usable_bytes: 4000,
                elapsed_ms: 200,
                tile_valid: 10,
                tile_total: 10,
            },
            ProbeSample {
                params: Params::new(3, 8),
                usable_bytes: 3000,
                elapsed_ms: 200,
                tile_valid: 9,
                tile_total: 10,
            },
            ProbeSample {
                params: Params::new(2, 8),
                usable_bytes: 1000,
                elapsed_ms: 200,
                tile_valid: 3,
                tile_total: 10,
            },
        ];
        let best = decide(&samples).unwrap();
        assert_eq!(best.params, Params::new(4, 16));
    }

    #[test]
    fn decide_drops_tier_when_rate_falls() {
        // 4/16 高容量但解码率 70%，3/8 稍慢但 85%：差距 >5 个点，保留上一档
        let samples = [
            ProbeSample {
                params: Params::new(4, 16),
                usable_bytes: 4000,
                elapsed_ms: 200,
                tile_valid: 7,
                tile_total: 10,
            },
            ProbeSample {
                params: Params::new(3, 8),
                usable_bytes: 3000,
                elapsed_ms: 200,
                tile_valid: 85,
                tile_total: 100,
            },
        ];
        let best = decide(&samples).unwrap();
        assert_eq!(best.params, Params::new(4, 16));
    }

    #[test]
    fn interval_stays_in_bounds() {
        let mut c = IntervalController::new(200);
        for _ in 0..50 {
            c.observe(99, 0.0);
        }
        assert_eq!(c.interval_ms(), 60);
        for _ in 0..50 {
            c.observe(10, 0.5);
        }
        assert_eq!(c.interval_ms(), 1000);
    }

    #[test]
    fn repair_and_quality_window() {
        assert_eq!(repair_count(100, 0.0, 3000), 3);
        assert_eq!(repair_count(100, 0.10, 3000), 20);
        let mut w = QualityWindow::default();
        assert!(!w.observe(6, 10));
        assert!(!w.observe(6, 10));
        assert!(w.observe(6, 10));
        assert!(!w.observe(9, 10));
    }

    #[test]
    fn gray_range_detects_flat_histogram() {
        let mut h = [0u8; 8];
        h[3] = 100;
        assert!(!gray_range_ok(&h));
        h[6] = 100;
        assert!(gray_range_ok(&h));
    }
}
