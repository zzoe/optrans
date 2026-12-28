//! 0.29 协议（与旧 0.28 路径并存）
//!
//! 与 0.28 的区别：
//! - 数据帧 tile 恢复 RS(255,217) 帧内纠错，再叠加 RaptorQ + 每 tile CRC；
//! - 发送端先循环握手页，收到接收端 READY 后才探测/发送（不盲发）；
//! - 控制帧（握手/探测/提交）用固定引导参数 4px、8 级灰度渲染（免 RS）；
//! - 数据帧载荷 = 若干 tile，tile 头 11B + N 个 RaptorQ 符号。
//!
//! 模块职责：
//! - [`codec`]：小端读写器
//! - [`frame`]：控制帧 / tile 的线格式与物理帧构建
//! - [`meta`]：握手 / 公告 / 提交 / 探测载荷
//! - [`feedback`]：剪贴板反馈报文
//! - [`volume`]：zstd 压缩、分卷、哈希
//! - [`resume`]：断点续传进度文件
//! - [`collector`]：RaptorQ 收集器
//! - [`probe`]：参数探测评分与自适应
//! - [`render`]：0.29 帧渲染与几何计算
//! - [`decode`]：0.29 帧解码（数据帧含 RS 纠错）
//! - [`session`]：会话常量与状态

pub mod codec;
pub mod collector;
pub mod decode;
pub mod feedback;
pub mod frame;
pub mod meta;
pub mod probe;
pub mod render;
pub mod resume;
pub mod session;
pub mod volume;

/// 0.29 报文 / 控制帧魔术字（'O','2'）
pub const MAGIC: u16 = 0x4F32;

/// 0.29 协议版本
pub const VERSION: u8 = 1;

/// 引导参数：每模块像素数（finder / 格式条 / 控制帧固定）
pub const GUIDE_MODULE_PIXELS: u32 = 4;

/// 引导参数：灰度级数（控制帧固定）
pub const GUIDE_GRAY_LEVELS: u32 = 8;

/// 引导参数：颜色编码（0 = 亮度）
pub const GUIDE_COLOR: u8 = 0;

/// 控制帧载荷上限（含 magic/ver/phase/CRC）
pub const MAX_CONTROL_BYTES: usize = 512;

/// 探测帧使用的伪卷号（不与真实分卷冲突）
pub const PROBE_VOLUME_ID: u8 = 0xFF;

/// 默认分卷大小：64 MiB
///
/// RaptorQ 的源块解码器需要在内存中持有整块符号与解码结果，块大小即内存
/// 峰值。1 GiB 单块会让两端各占 2 GiB 以上，beta.1 取 64 MiB（约 128 MiB
/// 峰值），最大文件 = 255 卷 × 64 MiB ≈ 16 GiB。
pub const DEFAULT_VOLUME_SIZE: u64 = 64 << 20;

/// 每卷源块数上限（RaptorQ 的 Z ≤ 255）
pub const MAX_BLOCKS_PER_VOLUME: u32 = 255;

/// 单源块发送符号上限
pub const MAX_SYMBOLS_PER_BLOCK: u32 = 3000;

/// 总符号量相对文件大小的上限倍数
pub const MAX_TOTAL_SYMBOL_RATIO: u64 = 5;

/// 默认帧间隔（毫秒）
pub const DEFAULT_FRAME_INTERVAL_MS: u64 = 200;
