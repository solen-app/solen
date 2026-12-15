//! 录制直播：盘里写已录的时长，日冕为这一小时走到哪，圆盘外缘的细环标出这一小时里断在哪里。

use solen_scene::Mode;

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
        Some(at) => tr_format!(
            "{at} 开始 · {size}",
            "{at} 開始 · {size}",
            "Started {at} · {size}"
        ),
        None => size,
    };
    let bitrate = if rate > 0. {
        let (number, unit) = stats::split(format::bitrate((rate * 8.) as u64));
        Stat::new(tr!("码率", "碼率", "Bitrate"), number).unit(unit)
    } else {
        Stat::new(tr!("码率", "碼率", "Bitrate"), "—")
    };
    Scene {
        stats: vec![
            bitrate,
            stats::bytes(tr!("已录", "已錄", "Recorded"), amount.bytes),
            stats::count(tr!("分片", "分片", "Segment"), amount.done, None),
            breaks(row),
        ],
        notes: vec![super::Note::plain(tr!(
            "直播录制不受总限速",
            "直播錄製不受總限速",
            "Live recording is not affected by the global speed limit"
        ))],
        gaps: Some(row.breaks.this_hour(recorded)),
        ..Scene::new(
            Readout {
                state: tr!("录制中", "錄製中", "Recording").into(),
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
    let stat = Stat::new(tr!("断流", "斷流", "Interruptions"), count.to_string());
    match (lost, count) {
        (true, _) => stat.unit(tr!("次 · 正在重连", "次 · 正在重連", " · Reconnecting")),
        (false, 0) => stat.unit(tr!("次", "次", "")),
        (false, _) => stat.unit(tr!("次 · 已接上", "次 · 已接上", " · Restored")),
    }
}
