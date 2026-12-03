//! 录制直播：盘里写已录的时长，日冕为这一小时走到哪，圆盘外缘的细环标出这一小时里断在哪里。

use hs_dlx_scene::Mode;

use super::{Around, Readout, Scene, stats, steps, stopped};
use crate::tasks::{Amount, Row, hour_share};
use crate::widgets::Stat;
use crate::{clock, format, theme};

pub(super) fn scene(row: &Row, _around: &Around<'_>) -> Scene {
    let amount = Amount::of(row).unwrap_or_default();
    let recorded = amount.duration;
    let seconds = recorded.as_secs_f64();
    let rate = if seconds > 0. {
        amount.bytes as f64 / seconds
    } else {
        0.
    };
    let size = format::bytes(amount.bytes);
    let line = match clock::day(row.task.created_at) {
        Some(at) => format!("{at} 开始 · {size}"),
        None => size,
    };
    let bitrate = if rate > 0. {
        let (number, unit) = stats::split(format::bitrate((rate * 8.) as u64));
        Stat::new("码率", number).unit(unit)
    } else {
        Stat::new("码率", "—")
    };
    Scene {
        stats: vec![
            bitrate,
            stats::bytes("已录", amount.bytes),
            stats::count("分片", amount.done, None),
            breaks(row),
        ],
        gaps: Some(row.breaks.this_hour(recorded)),
        ..Scene::new(
            Readout {
                state: "录制中".into(),
                tone: theme::live(),
                big: stopped::time(recorded),
                line,
            },
            Mode::Recording {
                hour: hour_share(recorded),
                rate,
            },
            steps::running(row, steps::sequence(&steps::stages(row), 0)),
        )
    }
}

/// 断流：断过几次，此刻接没接上。
fn breaks(row: &Row) -> Stat {
    let lost = row
        .progress
        .as_ref()
        .is_some_and(|progress| progress.refresh_errors.iter().any(Option::is_some));
    let count = row.breaks.count();
    let stat = Stat::new("断流", count.to_string());
    match (lost, count) {
        (true, _) => stat.unit("次 · 正在重连"),
        (false, 0) => stat.unit("次"),
        (false, _) => stat.unit("次 · 已接上"),
    }
}
