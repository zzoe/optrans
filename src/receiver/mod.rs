//! 接收端模块
//!
//! 负责帧解码和文件重组（屏幕截取见 `crate::platform`）：
//! - **collect**: 帧收集器，去重、分类存储、FEC 恢复
//! - **reassemble**: 文件组装器，按块索引排序拼接、SHA-256 校验、写文件
//! - **reporter**: 反馈上报器，写缺口快照 REPORT / 结果 DONE 到剪贴板
//! - **engine**: 接收端流水线引擎，协调 capture、decode、aggregator 线程

pub mod collect;
pub mod reassemble;
pub mod reporter;

/// 接收端流水线引擎（capture → decode → aggregate → file）
pub mod engine;

/// 0.29 接收端（剪贴板反馈 + RaptorQ + 分卷续传）
pub mod run29;
