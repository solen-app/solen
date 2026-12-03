//! 直播录制断在哪里：缺了片，或来源接不上、另起了会话。只在内存里，重开应用后从下一次进度重新记。

use std::time::Duration;

use hs_m3u8_core::Progress;

const HOUR: u64 = 3600;

#[derive(Debug, Default)]
pub struct Breaks {
    /// 最近看到的会话编号
    session: Option<u32>,
    /// 各次断开的位置（已录时长），按先后；同一位置的缺片与另起会话是同一次
    at: Vec<Duration>,
}

impl Breaks {
    /// 记下一次录制进度：缺的片数比 `before`（同一次运行的上一次进度，新的运行为 None）多，或会话编号与之前看到的
    /// 不同，即断开了一次。返回另起的会话编号。
    pub fn observe(&mut self, before: Option<&Progress>, now: &Progress) -> Option<u32> {
        let missed = |p: &Progress| p.segments.failed + p.segments.expired;
        let restarted = now
            .session
            .filter(|session| self.session.is_some_and(|was| was != *session));
        self.session = now.session.or(self.session);
        if (missed(now) > before.map_or(0, missed) || restarted.is_some())
            && self.at.last() != Some(&now.duration)
        {
            self.at.push(now.duration);
        }
        restarted
    }

    /// 断开过几次。
    pub fn count(&self) -> usize {
        self.at.len()
    }

    /// 录到 `recorded` 时，这一小时里断开的各处在一小时里的比例（0 到 1）。
    pub fn this_hour(&self, recorded: Duration) -> Vec<f32> {
        let hour = recorded.as_secs() / HOUR;
        self.at
            .iter()
            .filter(|at| at.as_secs() / HOUR == hour)
            .map(|at| hour_share(*at))
            .collect()
    }
}

/// 已录时长 `at` 在它那一小时里走到哪（0 到 1）。
pub fn hour_share(at: Duration) -> f32 {
    (at.as_secs() % HOUR) as f32 / HOUR as f32
}

#[cfg(test)]
mod tests {
    use hs_m3u8_core::SegmentCounts;

    use super::*;

    fn at(secs: u64, failed: usize, session: u32) -> Progress {
        Progress {
            duration: Duration::from_secs(secs),
            session: Some(session),
            segments: SegmentCounts {
                failed,
                ..SegmentCounts::default()
            },
            ..Progress::default()
        }
    }

    /// 缺片与另起会话在同一处算断开一次；新的运行缺片数从零起；只画这一小时里的。
    #[test]
    fn breaks_are_counted_once_per_place() {
        let mut breaks = Breaks::default();
        let first = at(600, 0, 0);
        assert_eq!(breaks.observe(None, &first), None);
        let missed = at(900, 2, 0);
        assert_eq!(breaks.observe(Some(&first), &missed), None);
        let restarted = at(900, 2, 1);
        assert_eq!(breaks.observe(Some(&missed), &restarted), Some(1));
        assert_eq!(breaks.count(), 1);
        // 续录：同一个会话、没有新缺片
        let resumed = at(4000, 0, 1);
        assert_eq!(breaks.observe(None, &resumed), None);
        let again = at(4500, 1, 1);
        assert_eq!(breaks.observe(Some(&resumed), &again), None);
        assert_eq!(breaks.count(), 2);
        assert_eq!(breaks.this_hour(Duration::from_secs(900)), [0.25]);
        assert_eq!(breaks.this_hour(Duration::from_secs(5000)), [0.25]);
    }
}
