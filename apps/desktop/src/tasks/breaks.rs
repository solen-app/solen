//! 录制时在圆盘上标出当前小时内的断流位置。

use std::time::Duration;

use solen_app::RecordingMark;

const HOUR: u64 = 3600;

/// 已录时长在当前小时内的比例。
pub fn hour_share(at: Duration) -> f32 {
    (at.as_secs() % HOUR) as f32 / HOUR as f32
}

pub fn this_hour(marks: &[RecordingMark], recorded: Duration) -> Vec<f32> {
    let hour = recorded.as_secs() / HOUR;
    marks
        .iter()
        .filter(|mark| mark.at.as_secs() / HOUR == hour)
        .map(|mark| hour_share(mark.at))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_live_ring_only_shows_the_current_hour() {
        let marks = [900, 4500].map(|seconds| RecordingMark {
            at: Duration::from_secs(seconds),
            missing: 1,
            ..RecordingMark::default()
        });
        assert_eq!(this_hour(&marks, Duration::from_secs(900)), [0.25]);
        assert_eq!(this_hour(&marks, Duration::from_secs(5000)), [0.25]);
        assert!(this_hour(&marks, Duration::from_secs(7200)).is_empty());
    }
}
