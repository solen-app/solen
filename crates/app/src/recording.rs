//! 按核心进度记录直播异常位置。位置为观察到变化时的已录时长，不是输出文件的精确时间戳。

use std::collections::HashMap;
use std::time::Duration;

use hs_m3u8_core::{Progress, Stage, TrackKind};
use serde::{Deserialize, Serialize};

/// 同一位置的重连和缺片合并成一条记录，两个原因可以同时存在。
#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecordingMark {
    pub at: Duration,
    pub reconnected: bool,
    /// 同一录制位置检测到的音视频缺片数。续录可能补齐或再次遇到同一缺片，取历次最大值。
    pub missing: usize,
}

/// 按已录时长排序的记录。保存最后一次会话编号，以便跨次续录识别新会话。
#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecordingLog {
    session: Option<u32>,
    marks: Vec<RecordingMark>,
}

impl RecordingLog {
    pub fn marks(&self) -> &[RecordingMark] {
        &self.marks
    }

    pub(crate) fn valid(&self) -> bool {
        self.session.is_some()
            && self.marks.windows(2).all(|pair| pair[0].at < pair[1].at)
            && self.marks.iter().all(|m| m.reconnected || m.missing > 0)
    }
}

/// 一轮录制的进度。缺片计数和待确认的刷新失败都不跨运行沿用。
#[derive(Debug, Default)]
pub struct RecordingRun {
    log: RecordingLog,
    missing: usize,
    /// 各位置在本轮运行中新增的缺片数。
    detected: HashMap<Duration, usize>,
    /// 刷新失败的音视频轨及当时已列出的分片最多能完成多少片。
    interrupted: Vec<(usize, usize)>,
}

impl RecordingRun {
    pub fn resume(log: RecordingLog) -> Self {
        Self {
            log,
            ..Self::default()
        }
    }

    pub fn marks(&self) -> &[RecordingMark] {
        self.log.marks()
    }

    pub(crate) fn finish(self) -> Option<RecordingLog> {
        self.log.session.map(|_| self.log)
    }

    /// HTTP-FLV 直播专用：在指定已录总时长位置记录一次断流重连或切段事件。
    pub fn record_flv_event(&mut self, at: Duration, reconnected: bool) {
        if self.log.session.is_none() {
            self.log.session = Some(0);
        }
        if !reconnected {
            return;
        }
        let marks = &mut self.log.marks;
        let index = marks
            .binary_search_by_key(&at, |m| m.at)
            .unwrap_or_else(|index| {
                marks.insert(
                    index,
                    RecordingMark {
                        at,
                        ..RecordingMark::default()
                    },
                );
                index
            });
        marks[index].reconnected = true;
    }

    /// 返回新会话编号。停止刷新、结束录制、切换会话都会清除刷新错误；重连以同轨收到新分片为准。
    pub fn observe(&mut self, now: &Progress) -> Option<u32> {
        let session = now.session?;
        let restarted = self
            .log
            .session
            .replace(session)
            .is_some_and(|prev| prev != session);
        let missed = now
            .segments
            .failed
            .saturating_add(now.segments.expired)
            .saturating_add(now.segments.gap);
        let missing = missed.saturating_sub(self.missing);
        self.missing = missed;
        let mut reconnected = false;
        if restarted {
            self.interrupted.clear();
        }
        if now.stage == Stage::Recording {
            for (i, (track, error)) in now.tracks.iter().zip(&now.refresh_errors).enumerate() {
                if track.kind == TrackKind::Subtitles {
                    continue;
                }
                let pos = self.interrupted.iter().position(|(index, _)| *index == i);
                if error.is_some() {
                    // 刷新失败时已排队的分片仍可能完成，先扣除已判失败的分片。
                    let pending_limit = track.segments.total.saturating_sub(track.segments.failed);
                    if let Some(pos) = pos {
                        self.interrupted[pos].1 = pending_limit;
                    } else {
                        self.interrupted.push((i, pending_limit));
                    }
                } else if let Some(pos) = pos
                    && track.segments.done > self.interrupted[pos].1
                {
                    self.interrupted.swap_remove(pos);
                    reconnected = true;
                }
            }
        }
        if reconnected || missing > 0 {
            let at = now.duration;
            let marks = &mut self.log.marks;
            let index = marks
                .binary_search_by_key(&at, |m| m.at)
                .unwrap_or_else(|index| {
                    marks.insert(
                        index,
                        RecordingMark {
                            at,
                            ..RecordingMark::default()
                        },
                    );
                    index
                });
            marks[index].reconnected |= reconnected;
            if missing > 0 {
                let count = self.detected.entry(at).or_default();
                *count = count.saturating_add(missing);
                marks[index].missing = marks[index].missing.max(*count);
            }
        }
        restarted.then_some(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hs_m3u8_core::{RefreshReason, SegmentCounts, TrackProgress};

    fn snapshot(seconds: u64, session: u32, failed: usize) -> Progress {
        Progress {
            stage: Stage::Recording,
            duration: Duration::from_secs(seconds),
            session: Some(session),
            segments: SegmentCounts {
                failed,
                ..SegmentCounts::default()
            },
            ..Progress::default()
        }
    }

    #[test]
    fn resuming_does_not_double_count_at_the_same_time_or_imply_recovery() {
        let mut first = RecordingRun::default();
        first.observe(&snapshot(10, 0, 0));
        first.observe(&snapshot(20, 0, 2));
        first.observe(&snapshot(21, 0, 2));
        let mut second = RecordingRun::resume(first.finish().unwrap());
        assert_eq!(second.observe(&snapshot(20, 1, 0)), Some(1));
        second.observe(&snapshot(20, 1, 1));
        second.observe(&snapshot(20, 1, 2));
        second.observe(&snapshot(25, 1, 3));
        assert_eq!(
            second.marks(),
            [
                RecordingMark {
                    at: Duration::from_secs(20),
                    reconnected: false,
                    missing: 2
                },
                RecordingMark {
                    at: Duration::from_secs(25),
                    reconnected: false,
                    missing: 1
                }
            ]
        );
    }

    #[test]
    fn clearing_a_refresh_error_alone_does_not_prove_recovery() {
        let mut run = RecordingRun::default();
        let mut now = snapshot(10, 0, 0);
        now.tracks.push(TrackProgress {
            kind: TrackKind::Video,
            segments: SegmentCounts {
                total: 4,
                ..SegmentCounts::default()
            },
            bytes: 0,
            unrecorded_tail: false,
        });
        now.refresh_errors.push(Some(RefreshReason::Empty));
        run.observe(&now);
        now.refresh_errors[0] = None;
        run.observe(&now);
        assert!(run.marks().is_empty());
        now.duration = Duration::from_secs(15);
        // 刷新列出了新分片，但新分片全是 404，完成数只包含切换前已排队的分片。
        now.tracks[0].segments = SegmentCounts {
            total: 5,
            done: 4,
            failed: 1,
            ..SegmentCounts::default()
        };
        now.segments = now.tracks[0].segments;
        run.observe(&now);
        assert_eq!(run.marks()[0].missing, 1);
        assert!(!run.marks()[0].reconnected);
        now.tracks[0].segments.total += 1;
        now.tracks[0].segments.done += 1;
        now.segments = now.tracks[0].segments;
        run.observe(&now);
        assert_eq!(
            run.marks(),
            [RecordingMark {
                at: now.duration,
                reconnected: true,
                missing: 1
            }]
        );
    }
}
