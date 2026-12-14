//! 跨模块共享常量
//!
//! 仅收录被多个模块引用的协议/调参常量。单模块使用的常量应就地定义在对应模块中，
//! 避免 constants 沦为"杂物间"——集中化的目的是共享，不是强制收纳。

/// 默认每模块像素数（正方形）
pub const MODULE_PIXELS_DEFAULT: u32 = 4;

/// RGBA 像素通道数
pub(crate) const RGBA_CHANNELS: usize = 4;

/// 默认帧间隔（毫秒）。
///
/// 200 是远程桌面链路的实测拐点：3420×2224 客户区下 100ms(10fps) 只有约
/// 21% 截图可用，200ms 时格式信息失败 0/2500、接近 100% 可解。
/// 启用反馈时 RateController 还会从 200 往下试探（下限约 120），自动逼近拐点；
/// 本地直连显示器可显式 `--frame-interval-ms 50` 提速。
pub const FRAME_INTERVAL_MS: u64 = 200;

/// 发送端编码图案四周的空白边距（像素）。
///
/// 默认 20px：提供边缘分离，帮助接收端定位时区分屏幕边缘与帧边界。
/// 接收端 finder 垂直扫描会向上/下探出帧边界约 6px（5 个模块的扫描窗），
/// 所以边距内最外沿 14px 以内不能放任何高对比内容。
pub const FRAME_MARGIN_PX_DEFAULT: u32 = 20;

/// 发送端窗口顶部进度带高度（像素）。
///
/// 独立于帧边距：进度条与帧计数文字画在这一带内，带下方仍保留
/// `FRAME_MARGIN_PX_DEFAULT` 的纯黑静默区，不会污染 finder 扫描窗。
/// 该带占用的高度直接从帧容量里扣除（约 6 个模块，~2% 帧数）。
pub const UI_BAND_PX: u32 = 26;

/// 默认灰度级数（8）
///
/// 级距 24（179 动态范围 / 7）在远程桌面视频编码下可稳定解码；
/// 16 级的级距仅 12，与编码器量化步长同量级，会被抹平导致整帧卡在
/// RS 纠错上限边缘（实测第 12 个 RS 块即越界）。级数越高帧数越少，
/// 但可靠性优先：8 级比 4 级少 15% 帧数，且解码几乎不出错。
pub const GRAY_LEVELS_DEFAULT: u32 = 8;

// ─── 帧内 RS(255,217) 编码参数 ───

/// RS 编码：数据码字数量
pub(crate) const RS_DATA_LEN: usize = 217;

/// RS 编码：校验码字数量
pub(crate) const RS_PARITY_LEN: usize = 38;

/// RS 编码：总码字数量
pub(crate) const RS_TOTAL_LEN: usize = 255;

// ─── 块级 FEC（前向纠错）参数 ───
//
// 远程桌面（Horizon/Citrix）协议层会因带宽自适应、变化检测合并等机制丢帧，
// sender 无法干预。采用块级 RS 纠删码做容错：每组 k 个数据块 + m 个校验块，
// 接收端收到任意 k 个分片即可恢复该组全部数据块。
//
// 实测 Horizon 漏帧率约 28%，取 k=128 m=64（容错 33%）留充足余量。
// RS(255,k) 上限 k+m ≤ 255，192 远低于上限，编译期校验。

/// FEC 每组数据分片数
pub(crate) const FEC_DATA_SHARDS: usize = 128;

/// FEC 每组校验分片数
pub(crate) const FEC_PARITY_SHARDS: usize = 64;
