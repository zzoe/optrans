//! 接收端反馈上报器
//!
//! 封装"写缺口快照 REPORT / 写结果 DONE"的逻辑，供 aggregator 调用。
//! 用 trait object 注入载体，便于测试时替换成内存 mock（不碰真实剪贴板）。

use crate::common::error::OptransResult;
use crate::common::feedback::{DeficitEntry, DoneResult, FeedbackMsg};
use crate::platform::feedback_channel::FeedbackChannel;
use crate::receiver::collect::FrameCollector;

#[cfg(test)]
use std::sync::{Arc, Mutex};

/// 反馈上报器
pub struct FeedbackReporter<C: FeedbackChannel + ?Sized> {
    channel: Box<C>,
    session_id: u32,
    report_seq: u16,
}

impl<C: FeedbackChannel + ?Sized> FeedbackReporter<C> {
    pub fn new(channel: Box<C>, session_id: u32) -> Self {
        Self {
            channel,
            session_id,
            report_seq: 0,
        }
    }

    /// 上报当前缺口快照
    ///
    /// 每次调用 report_seq +1（单调递增，发送端靠它丢弃旧快照）。
    pub fn report(
        &mut self,
        collector: &FrameCollector,
        window_ok: u16,
        window_total: u16,
    ) -> OptransResult<()> {
        self.report_repeated(collector, window_ok, window_total, 1)
    }

    /// 上报缺口快照并重复写 `repeats` 次（同一 report_seq，幂等）
    ///
    /// 用于锁定握手这类关键报文：剪贴板载体偶发丢写，重复一次显著提高到达率；
    /// 发送端按 (session_id, report_seq) 去重，重复写同内容无副作用。
    pub fn report_repeated(
        &mut self,
        collector: &FrameCollector,
        window_ok: u16,
        window_total: u16,
        repeats: usize,
    ) -> OptransResult<()> {
        let deficits: Vec<DeficitEntry> = collector
            .group_deficits()
            .into_iter()
            .map(|(group_idx, deficit)| DeficitEntry { group_idx, deficit })
            .collect();
        self.report_seq = self.report_seq.wrapping_add(1);
        let quality = if window_total == 0 {
            100
        } else {
            ((window_ok as u32 * 100) / window_total as u32).min(100) as u8
        };
        // 缺失数据块位图：让发送端能直接补块（不只补 parity）
        let missing = collector.missing_block_bitmap();
        let msg = FeedbackMsg::Report {
            session_id: self.session_id,
            report_seq: self.report_seq,
            window_ok,
            window_total,
            quality,
            deficits,
            missing,
        };

        let repeats = repeats.max(1);
        let mut last: OptransResult<()> = Ok(());
        for i in 0..repeats {
            last = self.channel.send(&msg);
            if last.is_err() {
                break;
            }
            if i + 1 < repeats {
                // 间隔一小段时间，避免连续两次写被剪贴板同步链路合并
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
        }
        last
    }

    /// 上报传输结果
    pub fn done(&self, result: DoneResult) -> OptransResult<()> {
        self.channel.send(&FeedbackMsg::Done {
            session_id: self.session_id,
            result,
        })
    }

    pub fn report_seq(&self) -> u16 {
        self.report_seq
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::feedback::FeedbackMsg as Msg;

    #[test]
    fn reporter_writes_monotonic_reports() {
        // 用真实编码路径：mock 的 write_text 收集文本，再 decode 回来
        #[derive(Default)]
        struct TextChannel(Arc<Mutex<Vec<String>>>);
        impl FeedbackChannel for TextChannel {
            fn write_text(&self, text: &str) -> OptransResult<()> {
                self.0.lock().unwrap().push(text.to_string());
                Ok(())
            }
            fn read_text(&self) -> OptransResult<Option<String>> {
                Ok(None)
            }
        }

        let texts = Arc::new(Mutex::new(Vec::new()));
        let ch = Box::new(TextChannel(Arc::clone(&texts)));
        let mut reporter = FeedbackReporter::new(ch as Box<dyn FeedbackChannel>, 0xAB);

        // 空 collector：无缺口
        let collector = FrameCollector::new();
        reporter.report(&collector, 90, 100).unwrap();
        reporter.report(&collector, 80, 100).unwrap();

        let captured = texts.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let m1 = crate::platform::feedback_channel::decode_feedback(&captured[0]).unwrap();
        let m2 = crate::platform::feedback_channel::decode_feedback(&captured[1]).unwrap();
        match (m1, m2) {
            (
                Msg::Report {
                    report_seq: s1,
                    quality: q1,
                    session_id: id1,
                    ..
                },
                Msg::Report {
                    report_seq: s2,
                    quality: q2,
                    session_id: id2,
                    ..
                },
            ) => {
                assert_eq!(s1, 1);
                assert_eq!(s2, 2);
                assert_eq!(q1, 90);
                assert_eq!(q2, 80);
                assert_eq!(id1, 0xAB);
                assert_eq!(id2, 0xAB);
            }
            _ => panic!("期望两条 REPORT"),
        }
    }

    #[test]
    fn reporter_repeated_writes_same_seq() {
        #[derive(Default)]
        struct TextChannel(Arc<Mutex<Vec<String>>>);
        impl FeedbackChannel for TextChannel {
            fn write_text(&self, text: &str) -> OptransResult<()> {
                self.0.lock().unwrap().push(text.to_string());
                Ok(())
            }
            fn read_text(&self) -> OptransResult<Option<String>> {
                Ok(None)
            }
        }
        let texts = Arc::new(Mutex::new(Vec::new()));
        let ch = Box::new(TextChannel(Arc::clone(&texts)));
        let mut reporter = FeedbackReporter::new(ch as Box<dyn FeedbackChannel>, 0xEF);
        let collector = FrameCollector::new();
        // 重复写两次：内容/seq 相同，发送端按 seq 去重
        reporter.report_repeated(&collector, 100, 100, 2).unwrap();

        let captured = texts.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0], captured[1]);
        match crate::platform::feedback_channel::decode_feedback(&captured[0]).unwrap() {
            Msg::Report { report_seq, .. } => assert_eq!(report_seq, 1),
            _ => panic!("期望 REPORT"),
        }
    }

    #[test]
    fn reporter_done() {
        #[derive(Default)]
        struct TextChannel(Arc<Mutex<Vec<String>>>);
        impl FeedbackChannel for TextChannel {
            fn write_text(&self, text: &str) -> OptransResult<()> {
                self.0.lock().unwrap().push(text.to_string());
                Ok(())
            }
            fn read_text(&self) -> OptransResult<Option<String>> {
                Ok(None)
            }
        }
        let texts = Arc::new(Mutex::new(Vec::new()));
        let ch = Box::new(TextChannel(Arc::clone(&texts)));
        let reporter = FeedbackReporter::new(ch as Box<dyn FeedbackChannel>, 0xCD);
        reporter.done(DoneResult::Ok).unwrap();
        let captured = texts.lock().unwrap();
        let m = crate::platform::feedback_channel::decode_feedback(&captured[0]).unwrap();
        assert_eq!(
            m,
            Msg::Done {
                session_id: 0xCD,
                result: DoneResult::Ok
            }
        );
    }
}
